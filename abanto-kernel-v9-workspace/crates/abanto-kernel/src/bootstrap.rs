//! Pure `#![no_std]` Limine Boot Protocol integration + `AKB9` header.
//! Zero external crates, zero hardcoded MMIO/port addresses.
//! Supports x86_64 (BIOS/UEFI), ARM64 (UEFI/DTB), and RISC-V 64 via Limine.

use crate::{capability, discovery, hal, hotplug, ipc, memory, module_loader, profile, scheduler};
use abanto_abi::{
    Akb9Header, BootHandoff, BootModule, CapPerm, DeviceClass, FbInfo, GuiAbiEntryFn,
    GuiAbiHandshake, GuiSurfaceGrant, IsaKind, KernelTelemetryView, MemRegion,
    SavedHardwareProfile, TelemetryNodeSummary, AKB9_MAGIC, GUI_ABI_VERSION, MAX_BOOT_MODULES,
    MAX_TELEMETRY_NODES,
};
use core::cell::UnsafeCell;
use core::ptr::write_volatile;

/// Embedded `AKB9` header placed in `.akb_header` (exact 64 bytes).
#[no_mangle]
#[used]
#[link_section = ".akb_header"]
pub static AKB9_IMAGE_HEADER: Akb9Header = Akb9Header {
    magic: AKB9_MAGIC,
    major_version: 9,
    flags: 0x0000_0007, // bit0=x86_64, bit1=aarch64, bit2=riscv64
    header_size: 64,
    x86_64_entry_offset: 0x0040,
    aarch64_entry_offset: 0x0080,
    riscv64_entry_offset: 0x00C0,
    reloc_base_hint: 0xFFFF_FFFF_8000_0000,
    payload_crc32: 0,
    reserved: 0,
    signature: *b"ABANTO90",
};

// ---------------------------------------------------------------------------
// Pure `#![no_std]` Limine Boot Protocol Request & Response ABI
// ---------------------------------------------------------------------------

const LIMINE_COMMON_MAGIC_0: u64 = 0xc7b1_dd30_df4c_8b88;
const LIMINE_COMMON_MAGIC_1: u64 = 0x0a82_e883_a194_f07b;

#[repr(transparent)]
pub struct LimineSlot<T>(UnsafeCell<T>);

// SAFETY: Limine populates response pointers before transferring control to the kernel.
unsafe impl<T> Sync for LimineSlot<T> {}

impl<T> LimineSlot<T> {
    pub const fn new(val: T) -> Self {
        Self(UnsafeCell::new(val))
    }

    #[inline]
    pub fn get(&self) -> *const T {
        self.0.get()
    }

    #[inline]
    pub fn get_mut(&self) -> *mut T {
        self.0.get()
    }
}

static KERNEL_BOOT_HANDOFF: LimineSlot<BootHandoff> = LimineSlot::new(BootHandoff::empty());

#[repr(C)]
pub struct LimineMarkersStart([u64; 4]);

#[repr(C)]
pub struct LimineMarkersEnd([u64; 2]);

#[repr(C)]
pub struct LimineBaseRevision([u64; 3]);

#[repr(C)]
pub struct LimineFile {
    pub revision: u64,
    pub address: *mut u8,
    pub size: u64,
    pub path: *const u8,
    pub cmdline: *const u8,
    pub media_type: u32,
    pub unused: u32,
    pub tftp_ip: u32,
    pub tftp_port: u32,
    pub partition_index: u32,
    pub mbr_disk_id: u32,
    pub gpt_disk_uuid: [u64; 2],
    pub gpt_part_uuid: [u64; 2],
    pub part_uuid: [u64; 2],
}

#[repr(C)]
pub struct LimineFramebuffer {
    pub address: *mut u8,
    pub width: u64,
    pub height: u64,
    pub pitch: u64,
    pub bpp: u16,
    pub memory_model: u8,
    pub red_mask_size: u8,
    pub red_mask_shift: u8,
    pub green_mask_size: u8,
    pub green_mask_shift: u8,
    pub blue_mask_size: u8,
    pub blue_mask_shift: u8,
    pub unused: [u8; 7],
    pub edid_size: u64,
    pub edid: *const u8,
}

#[repr(C)]
pub struct LimineFramebufferResponse {
    pub revision: u64,
    pub framebuffer_count: u64,
    pub framebuffers: *const *const LimineFramebuffer,
}

#[repr(C)]
pub struct LimineFramebufferRequest {
    pub id: [u64; 4],
    pub revision: u64,
    pub response: *const LimineFramebufferResponse,
}

#[repr(C)]
pub struct LimineMemmapEntry {
    pub base: u64,
    pub length: u64,
    pub entry_type: u64,
}

#[repr(C)]
pub struct LimineMemmapResponse {
    pub revision: u64,
    pub entry_count: u64,
    pub entries: *const *const LimineMemmapEntry,
}

#[repr(C)]
pub struct LimineMemmapRequest {
    pub id: [u64; 4],
    pub revision: u64,
    pub response: *const LimineMemmapResponse,
}

#[repr(C)]
pub struct LimineHhdmResponse {
    pub revision: u64,
    pub offset: u64,
}

#[repr(C)]
pub struct LimineHhdmRequest {
    pub id: [u64; 4],
    pub revision: u64,
    pub response: *const LimineHhdmResponse,
}

#[repr(C)]
pub struct LimineRsdpResponse {
    pub revision: u64,
    pub address: *const u8,
}

#[repr(C)]
pub struct LimineRsdpRequest {
    pub id: [u64; 4],
    pub revision: u64,
    pub response: *const LimineRsdpResponse,
}

#[repr(C)]
pub struct LimineDtbResponse {
    pub revision: u64,
    pub dtb_ptr: *const u8,
}

#[repr(C)]
pub struct LimineDtbRequest {
    pub id: [u64; 4],
    pub revision: u64,
    pub response: *const LimineDtbResponse,
}

#[repr(C)]
pub struct LimineModuleResponse {
    pub revision: u64,
    pub module_count: u64,
    pub modules: *const *const LimineFile,
}

#[repr(C)]
pub struct LimineModuleRequest {
    pub id: [u64; 4],
    pub revision: u64,
    pub response: *const LimineModuleResponse,
    pub internal_module_count: u64,
    pub internal_modules: *const u8,
}

#[no_mangle]
#[used]
#[link_section = ".limine_reqs_start"]
pub static LIMINE_REQ_START: LimineMarkersStart = LimineMarkersStart([
    0xf6b8_f4b3_9de7_d1ae,
    0xfab9_1a69_40fc_b9cf,
    0x785c_6ed0_15d3_e316,
    0x181e_920a_7852_b9d9,
]);

#[no_mangle]
#[used]
#[link_section = ".limine_reqs"]
pub static LIMINE_BASE_REV: LimineSlot<LimineBaseRevision> = LimineSlot::new(LimineBaseRevision([
    0xf956_2b2d_5c95_a6c8,
    0x6a7b_3849_4453_6bdc,
    2,
]));

#[no_mangle]
#[used]
#[link_section = ".limine_reqs"]
pub static LIMINE_FB_REQ: LimineSlot<LimineFramebufferRequest> =
    LimineSlot::new(LimineFramebufferRequest {
        id: [LIMINE_COMMON_MAGIC_0, LIMINE_COMMON_MAGIC_1, 0x9d58_27dc_d881_dd75, 0xa314_8604_f6fa_b11b],
        revision: 0,
        response: core::ptr::null(),
    });

#[no_mangle]
#[used]
#[link_section = ".limine_reqs"]
pub static LIMINE_MEMMAP_REQ: LimineSlot<LimineMemmapRequest> =
    LimineSlot::new(LimineMemmapRequest {
        id: [LIMINE_COMMON_MAGIC_0, LIMINE_COMMON_MAGIC_1, 0x67cf_3d9d_378a_806f, 0xe304_acdf_c50c_3c62],
        revision: 0,
        response: core::ptr::null(),
    });

#[no_mangle]
#[used]
#[link_section = ".limine_reqs"]
pub static LIMINE_HHDM_REQ: LimineSlot<LimineHhdmRequest> =
    LimineSlot::new(LimineHhdmRequest {
        id: [LIMINE_COMMON_MAGIC_0, LIMINE_COMMON_MAGIC_1, 0x48dc_f1cb_8ad2_b852, 0x6398_4e95_9a98_244b],
        revision: 0,
        response: core::ptr::null(),
    });

#[no_mangle]
#[used]
#[link_section = ".limine_reqs"]
pub static LIMINE_RSDP_REQ: LimineSlot<LimineRsdpRequest> =
    LimineSlot::new(LimineRsdpRequest {
        id: [LIMINE_COMMON_MAGIC_0, LIMINE_COMMON_MAGIC_1, 0xc5e7_7b6b_397e_7b43, 0x2763_7845_accd_cf3c],
        revision: 0,
        response: core::ptr::null(),
    });

#[no_mangle]
#[used]
#[link_section = ".limine_reqs"]
pub static LIMINE_DTB_REQ: LimineSlot<LimineDtbRequest> =
    LimineSlot::new(LimineDtbRequest {
        id: [LIMINE_COMMON_MAGIC_0, LIMINE_COMMON_MAGIC_1, 0xb40d_db48_fb54_bac7, 0x5450_8149_3f81_ffb7],
        revision: 0,
        response: core::ptr::null(),
    });

#[no_mangle]
#[used]
#[link_section = ".limine_reqs"]
pub static LIMINE_MODULE_REQ: LimineSlot<LimineModuleRequest> =
    LimineSlot::new(LimineModuleRequest {
        id: [LIMINE_COMMON_MAGIC_0, LIMINE_COMMON_MAGIC_1, 0x3e7e_2797_02be_32af, 0xca1c_4f3b_d128_0cee],
        revision: 0,
        response: core::ptr::null(),
        internal_module_count: 0,
        internal_modules: core::ptr::null(),
    });

#[no_mangle]
#[used]
#[link_section = ".limine_reqs_end"]
pub static LIMINE_REQ_END: LimineMarkersEnd = LimineMarkersEnd([
    0xadc0_e053_1bb1_0d03,
    0x9572_709f_3176_4c62,
]);

/// Instant ISA auto-detect: resolves host architecture cleanly.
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

fn cstr_contains(ptr: *const u8, needle: &[u8]) -> bool {
    if ptr.is_null() || needle.is_empty() {
        return false;
    }
    let mut len = 0usize;
    while len < 256 {
        // SAFETY: Limine guarantees module paths and cmdlines are NUL-terminated.
        if unsafe { *ptr.add(len) } == 0 {
            break;
        }
        len += 1;
    }
    if len < needle.len() {
        return false;
    }
    let mut i = 0;
    while i + needle.len() <= len {
        let mut matched = true;
        let mut j = 0;
        while j < needle.len() {
            // SAFETY: Bounded by scanned NUL length above.
            if unsafe { *ptr.add(i + j) } != needle[j] {
                matched = false;
                break;
            }
            j += 1;
        }
        if matched {
            return true;
        }
        i += 1;
    }
    false
}

/// Collects all Limine boot responses directly into static `.bss` `BootHandoff` (zero stack copy).
fn collect_limine_handoff_into(bh: &mut BootHandoff) {
    bh.isa = detect_isa();

    // SAFETY: Reading Limine request slots populated before kernel entry.
    unsafe {
        let hhdm_resp = core::ptr::read_volatile(&(*LIMINE_HHDM_REQ.get()).response);
        if !hhdm_resp.is_null() {
            bh.hhdm_offset = (*hhdm_resp).offset;
        }

        let rsdp_resp = core::ptr::read_volatile(&(*LIMINE_RSDP_REQ.get()).response);
        if !rsdp_resp.is_null() && !(*rsdp_resp).address.is_null() {
            let addr = (*rsdp_resp).address as u64;
            bh.rsdp_phys = if bh.hhdm_offset != 0 && addr >= bh.hhdm_offset {
                addr - bh.hhdm_offset
            } else {
                addr
            };
        }

        let dtb_resp = core::ptr::read_volatile(&(*LIMINE_DTB_REQ.get()).response);
        if !dtb_resp.is_null() && !(*dtb_resp).dtb_ptr.is_null() {
            let addr = (*dtb_resp).dtb_ptr as u64;
            bh.dtb_phys = if bh.hhdm_offset != 0 && addr >= bh.hhdm_offset {
                addr - bh.hhdm_offset
            } else {
                addr
            };
        }

        let fb_resp = core::ptr::read_volatile(&(*LIMINE_FB_REQ.get()).response);
        if !fb_resp.is_null() && (*fb_resp).framebuffer_count > 0 && !(*fb_resp).framebuffers.is_null() {
            let fb_ptr = *(*fb_resp).framebuffers;
            if !fb_ptr.is_null() {
                let fb = &*fb_ptr;
                let stride_px = (fb.pitch / 4) as u32;
                bh.fb = FbInfo {
                    phys_addr: fb.address as u64,
                    size_bytes: fb.pitch.saturating_mul(fb.height),
                    width: fb.width as u32,
                    height: fb.height as u32,
                    stride_pixels: stride_px,
                    pixel_format: fb.bpp as u32,
                };
            }
        }

        let mm_resp = core::ptr::read_volatile(&(*LIMINE_MEMMAP_REQ.get()).response);
        if !mm_resp.is_null() && !(*mm_resp).entries.is_null() {
            let count = (*mm_resp).entry_count as usize;
            let mut i = 0;
            while i < count && bh.region_count < bh.regions.len() {
                let entry_ptr = *(*mm_resp).entries.add(i);
                if !entry_ptr.is_null() {
                    let e = &*entry_ptr;
                    let kind = match e.entry_type {
                        0 => 1, // usable RAM
                        4 => 3, // bootloader reclaimable
                        _ => 2, // reserved / MMIO / framebuffer
                    };
                    if kind == 1 || kind == 3 {
                        if bh.region_count > 0 {
                            let prev = &mut bh.regions[bh.region_count - 1];
                            if prev.kind == kind && prev.base.saturating_add(prev.length) == e.base {
                                prev.length = prev.length.saturating_add(e.length);
                                i += 1;
                                continue;
                            }
                        }
                        bh.regions[bh.region_count] = MemRegion {
                            base: e.base,
                            length: e.length,
                            kind,
                            _pad: 0,
                        };
                        bh.region_count += 1;
                    }
                }
                i += 1;
            }
        }

        let mod_resp = core::ptr::read_volatile(&(*LIMINE_MODULE_REQ.get()).response);
        if !mod_resp.is_null() && !(*mod_resp).modules.is_null() {
            let count = (*mod_resp).module_count as usize;
            let mut i = 0;
            while i < count && bh.module_count < MAX_BOOT_MODULES {
                let file_ptr = *(*mod_resp).modules.add(i);
                if !file_ptr.is_null() {
                    let f = &*file_ptr;
                    let kind = if cstr_contains(f.path, b"abanto-os") {
                        1
                    } else if cstr_contains(f.path, b"abanto-drivers") {
                        2
                    } else if cstr_contains(f.path, b"asutra-gui") {
                        3
                    } else if cstr_contains(f.path, b"hardware.profile") {
                        bh.boot_profile_phys = f.address as u64;
                        bh.boot_profile_len = f.size as usize;
                        4
                    } else {
                        0
                    };
                    bh.modules[bh.module_count] = BootModule {
                        addr: f.address as u64,
                        size: f.size,
                        kind,
                        _pad: [0; 7],
                    };
                    bh.module_count += 1;
                }
                i += 1;
            }
        }
    }

    if bh.rsdp_phys != 0 {
        let (space, base) = discovery::discover_spcr_serial(bh.rsdp_phys, bh.hhdm_offset);
        bh.serial_addr_space = space;
        bh.serial_base = base;
    }
}

/// Emits a zero-hardcoded-address boot message to ACPI SPCR / DTB-discovered UART if present.
fn emit_dynamic_serial(addr_space: u8, base: u64, hhdm_offset: u64, msg: &[u8]) {
    if addr_space == 0 || base == 0 {
        return;
    }
    if addr_space == 1 {
        let virt = base.wrapping_add(hhdm_offset);
        for &b in msg {
            // SAFETY: `base` originates dynamically from ACPI SPCR or DTB, mapped via HHDM.
            unsafe { write_volatile(virt as *mut u8, b) };
        }
    } else if addr_space == 2 {
        #[cfg(target_arch = "x86_64")]
        for &b in msg {
            let port = base as u16;
            // SAFETY: Port number came dynamically from ACPI SPCR table (never hardcoded).
            unsafe {
                core::arch::asm!(
                    "out dx, al",
                    in("dx") port,
                    in("al") b,
                    options(nomem, nostack, preserves_flags),
                );
            }
        }
    }
}

/// Builds the read-only `KernelTelemetryView` exported across the `Kernel -> GUI` ABI.
fn build_telemetry_view(handoff: &BootHandoff, active: &SavedHardwareProfile) -> KernelTelemetryView {
    let mut total_ram_bytes: u64 = 0;
    let mut r = 0usize;
    while r < handoff.region_count && r < handoff.regions.len() {
        let reg = handoff.regions[r];
        if reg.kind == 1 || reg.kind == 3 {
            total_ram_bytes = total_ram_bytes.saturating_add(reg.length);
        }
        r += 1;
    }

    let req_runtime_addr = (&LIMINE_REQ_START as *const LimineMarkersStart) as u64;
    let kaslr_active = if handoff.kaslr_active != 0 || req_runtime_addr != 0xFFFF_FFFF_8000_0000 {
        1u8
    } else {
        0u8
    };
    let rsdp_or_dtb_phys = if handoff.rsdp_phys != 0 { handoff.rsdp_phys } else { handoff.dtb_phys };

    let mut view = KernelTelemetryView::empty();
    view.isa = active.isa;
    view.kaslr_active = kaslr_active;
    view.node_count = active.node_count;
    view.total_ram_mb = total_ram_bytes / (1024 * 1024);
    view.rsdp_or_dtb_phys = rsdp_or_dtb_phys;
    view.ecam_base = active.ecam_base;
    view.intc_base = active.intc_base;
    view.timer_base = active.timer_base;
    view.profile_crc32 = active.crc32;

    let count = (active.node_count as usize).min(MAX_TELEMETRY_NODES);
    let mut i = 0usize;
    while i < count {
        let n = active.nodes[i];
        view.nodes[i] = TelemetryNodeSummary {
            bus: n.bus,
            dev: n.device,
            func: n.function,
            logical_class: n.logical_class,
            irq_vector: n.irq_vector,
            bar0_phys: n.bars[0].phys_addr,
        };
        i += 1;
    }
    view
}

/// Dispatches the independent `asutra-gui.aui` ELF64 module via capability-gated GUI ABI.
fn dispatch_independent_gui(handoff: &BootHandoff, active: &SavedHardwareProfile) -> i32 {
    let mut gui_mod = BootModule::empty();
    let mut i = 0usize;
    while i < handoff.module_count && i < MAX_BOOT_MODULES {
        if handoff.modules[i].kind == 3 && handoff.modules[i].addr != 0 {
            gui_mod = handoff.modules[i];
            break;
        }
        i += 1;
    }
    if gui_mod.addr == 0 {
        return -10;
    }

    let Some(entry_addr) =
        module_loader::load_elf64_module(gui_mod.addr, gui_mod.size, handoff.hhdm_offset)
    else {
        return -11;
    };

    let fb_cap = capability::mint_for_node(
        0,
        DeviceClass::DisplayGpu,
        handoff.fb.phys_addr,
        handoff.fb.size_bytes,
        0,
        CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::FB_PRESENT,
    );

    let handshake = GuiAbiHandshake {
        abi_version: GUI_ABI_VERSION,
        frame_seq: 0,
        surface: GuiSurfaceGrant {
            cap: fb_cap,
            fb: handoff.fb,
            hid_event_ring: &ipc::GUI_EVENT_RING as *const _,
        },
        telemetry: build_telemetry_view(handoff, active),
    };

    // SAFETY: `entry_addr` is a validated, relocated `ET_DYN` ELF64 entry point matching `GuiAbiEntryFn`.
    let entry_fn: GuiAbiEntryFn = unsafe { core::mem::transmute(entry_addr) };
    entry_fn(&handshake)
}

/// Direct Universal UEFI Loader entry point (`ENTRY(abanto_uefi_entry)`).
#[no_mangle]
#[link_section = ".text.boot"]
pub extern "C" fn abanto_uefi_entry(handoff_ptr: *const BootHandoff) -> ! {
    if handoff_ptr.is_null() {
        loop {
            hal::cpu_relax_wait();
        }
    }
    let bh_ptr = KERNEL_BOOT_HANDOFF.get_mut();
    // SAFETY: Single-core BSP entry copies `BootHandoff` into static `.bss` storage with zero stack bloat.
    let handoff = unsafe {
        core::ptr::copy_nonoverlapping(handoff_ptr, bh_ptr, 1);
        &mut *bh_ptr
    };
    abanto_universal_main(handoff);
}

/// Optional Limine ELF64 entry point preserved for multi-protocol compatibility.
#[no_mangle]
pub extern "C" fn abanto_limine_entry() -> ! {
    // SAFETY: Limine clears base revision word 2 to 0 when the requested revision is supported.
    let rev = unsafe { core::ptr::read_volatile(&(*LIMINE_BASE_REV.get()).0[2]) };
    if rev != 0 {
        loop {
            hal::cpu_relax_wait();
        }
    }
    // SAFETY: Single-core BSP entry populates static `.bss` `KERNEL_BOOT_HANDOFF`.
    let handoff = unsafe { &mut *KERNEL_BOOT_HANDOFF.get_mut() };
    collect_limine_handoff_into(handoff);
    abanto_universal_main(handoff);
}

/// Single unified Rust core entered across x86_64, ARM64, and RISC-V 64.
/// Strictly UI-free: all graphics and font rendering live inside `asutra-gui.aui`.
#[no_mangle]
pub extern "Rust" fn abanto_universal_main(handoff: &mut BootHandoff) -> ! {
    if handoff.isa == IsaKind::Unknown {
        handoff.isa = detect_isa();
    }

    // Discover dynamic ACPI SPCR UART if booted directly from UEFI loader.
    if handoff.serial_addr_space == 0 && handoff.rsdp_phys != 0 {
        let (space, base) = discovery::discover_spcr_serial(handoff.rsdp_phys, handoff.hhdm_offset);
        handoff.serial_addr_space = space;
        handoff.serial_base = base;
    }

    // 1. Initialize static frame allocator from firmware memory map.
    memory::init_from_handoff(handoff);

    // 2. Reset zero-trust capability table, IPC rings, and scheduler.
    capability::init_table();
    ipc::init_channels();
    scheduler::init_scheduler();

    // 3. First-boot full zero-knowledge hardware scan OR fast-boot from saved profile.
    if let Some(loaded) = profile::try_fast_boot_load(handoff) {
        profile::install_active_profile(loaded);
    } else {
        let mut fresh = discovery::perform_full_scan(handoff);
        fresh.isa = handoff.isa;
        fresh.generation = 1;
        fresh.seal();
        profile::install_active_profile(fresh);
        profile::mark_persist_dirty();
    }

    // 4. Emit boot status to dynamically discovered ACPI SPCR / DTB UART (if present).
    emit_dynamic_serial(
        handoff.serial_addr_space,
        handoff.serial_base,
        handoff.hhdm_offset,
        b"[ABANTO-KERNEL v9.0] Universal AKB9 (3-ISA Fat) boot OK; scan sealed.\r\n",
    );

    // 5. Activate real hardware MMU isolation + CPU trap vectors, then INTC & Timer.
    let active = profile::snapshot();
    let _mapped_pages = hal::init_mmu_and_traps(handoff, &active);
    let intc_virt = if active.intc_base != 0 { active.intc_base + handoff.hhdm_offset } else { 0 };
    let timer_virt = if active.timer_base != 0 { active.timer_base + handoff.hhdm_offset } else { 0 };
    hal::init_platform(active.isa, intc_virt, timer_virt);

    // 6. Invoke independent `asutra-gui.aui` across capability-gated GUI ABI boundary.
    let gui_rc = dispatch_independent_gui(handoff, &active);
    let gui_msg = if gui_rc == 0 {
        b"[ABANTO-KERNEL v9.0] GUI ABI handoff OK (asutra-gui.aui active).\r\n".as_slice()
    } else {
        b"[ABANTO-KERNEL v9.0] GUI ABI handoff skipped/failed (headless mode).\r\n".as_slice()
    };
    emit_dynamic_serial(
        handoff.serial_addr_space,
        handoff.serial_base,
        handoff.hhdm_offset,
        gui_msg,
    );

    // 7. Start live hot-plug monitor loop and dispatch Ring-3 scheduler ticks.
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
