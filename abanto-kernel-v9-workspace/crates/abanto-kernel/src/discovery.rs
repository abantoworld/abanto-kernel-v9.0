//! Zero-Prior-Knowledge Firmware & Bus Discovery Engine.
//! Parses ACPI (RSDP/XSDT/MCFG/MADT/HPET) on UEFI/x86_64 and FDT/DTB on ARM64/RISC-V,
//! then enumerates Multi-Segment PCIe ECAM strictly by Class/Subclass/ProgIF (no vendor IDs).

use crate::{capability, hal};
use abanto_abi::{
    BootHandoff, CapPerm, DeviceClass, HardwareNode, MmioBar, PciSegmentDesc,
    SavedHardwareProfile, MAX_HARDWARE_NODES, MAX_MMIO_BARS, MAX_PCIE_SEGMENTS,
};

#[repr(C, packed)]
struct AcpiRsdp {
    signature: [u8; 8],
    checksum: u8,
    oem_id: [u8; 6],
    revision: u8,
    rsdt_addr: u32,
    length: u32,
    xsdt_addr: u64,
    ext_checksum: u8,
    reserved: [u8; 3],
}

#[repr(C, packed)]
struct AcpiSdtHeader {
    signature: [u8; 4],
    length: u32,
    revision: u8,
    checksum: u8,
    oem_id: [u8; 6],
    oem_table_id: [u8; 8],
    oem_rev: u32,
    creator_id: u32,
    creator_rev: u32,
}

#[repr(C, packed)]
struct McfgEntry {
    base_address: u64,
    pci_segment: u16,
    start_bus: u8,
    end_bus: u8,
    reserved: u32,
}

#[repr(C, packed)]
struct FdtHeader {
    magic_be: u32,
    totalsize_be: u32,
    off_dt_struct_be: u32,
    off_dt_strings_be: u32,
    off_mem_rsvmap_be: u32,
    version_be: u32,
    last_comp_version_be: u32,
    boot_cpuid_phys_be: u32,
    size_dt_strings_be: u32,
    size_dt_struct_be: u32,
}

const FDT_MAGIC: u32 = 0xD00D_FEED;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;
const FDT_END: u32 = 9;

#[inline]
fn phys_to_virt(phys: u64, hhdm_offset: u64) -> u64 {
    if phys == 0 { 0 } else { phys.wrapping_add(hhdm_offset) }
}

fn register_segment(profile: &mut SavedHardwareProfile, seg: PciSegmentDesc) {
    if seg.ecam_base == 0 || seg.start_bus > seg.end_bus {
        return;
    }
    let mut i = 0usize;
    while i < profile.segment_count as usize && i < MAX_PCIE_SEGMENTS {
        if profile.segments[i].ecam_base == seg.ecam_base
            && profile.segments[i].segment_group == seg.segment_group
        {
            return;
        }
        i += 1;
    }
    let cnt = profile.segment_count as usize;
    if cnt < MAX_PCIE_SEGMENTS {
        profile.segments[cnt] = seg;
        profile.segment_count = (cnt + 1) as u8;
    }
    if profile.ecam_base == 0 {
        profile.ecam_base = seg.ecam_base;
    }
}

/// Executes a cold-boot full scan using firmware-supplied ACPI RSDP or DTB pointers.
pub fn perform_full_scan(handoff: &BootHandoff) -> SavedHardwareProfile {
    let mut profile = SavedHardwareProfile::empty();
    profile.isa = handoff.isa;
    profile.fb = handoff.fb;
    let hhdm = handoff.hhdm_offset;

    let mut s = 0usize;
    while s < handoff.segment_count as usize && s < MAX_PCIE_SEGMENTS {
        register_segment(&mut profile, handoff.segments[s]);
        s += 1;
    }

    if handoff.rsdp_phys != 0 {
        parse_acpi(handoff.rsdp_phys, hhdm, &mut profile);
    }
    if handoff.dtb_phys != 0 {
        parse_fdt(phys_to_virt(handoff.dtb_phys, hhdm), &mut profile);
    }

    if profile.fb.phys_addr != 0 && (profile.node_count as usize) < MAX_HARDWARE_NODES {
        let idx = profile.node_count as usize;
        let mut node = HardwareNode::empty();
        node.class_code = 0x03;
        node.subclass = 0x00;
        node.logical_class = DeviceClass::DisplayGpu;
        node.present = 1;
        node.bar_count = 1;
        node.bars[0] = MmioBar {
            phys_addr: profile.fb.phys_addr,
            size: profile.fb.size_bytes,
            is_prefetchable: 1,
            is_64bit: 1,
            active: 1,
            _pad: 0,
        };
        node.cap = capability::mint_for_node(
            idx as u16,
            DeviceClass::DisplayGpu,
            profile.fb.phys_addr,
            profile.fb.size_bytes,
            0,
            CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::FB_PRESENT,
        );
        profile.nodes[idx] = node;
        profile.node_count += 1;
    }

    let seg_total = profile.segment_count as usize;
    let mut seg_idx = 0usize;
    while seg_idx < seg_total && seg_idx < MAX_PCIE_SEGMENTS {
        let seg = profile.segments[seg_idx];
        scan_pcie_segment(seg, hhdm, handoff.fb.phys_addr, handoff.fb.size_bytes, &mut profile);
        seg_idx += 1;
    }

    profile
}

fn verify_acpi_checksum(ptr: *const u8, len: usize) -> bool {
    let mut sum: u8 = 0;
    let mut i = 0;
    while i < len {
        // SAFETY: Caller guarantees `[ptr, ptr + len)` is readable ACPI table memory.
        sum = sum.wrapping_add(unsafe { *ptr.add(i) });
        i += 1;
    }
    sum == 0
}

fn parse_acpi(rsdp_phys: u64, hhdm: u64, profile: &mut SavedHardwareProfile) {
    let rsdp_ptr = phys_to_virt(rsdp_phys, hhdm) as *const AcpiRsdp;
    // SAFETY: `rsdp_phys` comes directly from firmware/Limine RSDP response mapped via HHDM.
    let rsdp = unsafe { core::ptr::read_unaligned(rsdp_ptr) };
    if &rsdp.signature != b"RSD PTR " || !verify_acpi_checksum(rsdp_ptr.cast::<u8>(), 20) {
        return;
    }

    let xsdt_phys = if rsdp.revision >= 2 && rsdp.xsdt_addr != 0 {
        rsdp.xsdt_addr
    } else {
        rsdp.rsdt_addr as u64
    };
    if xsdt_phys == 0 {
        return;
    }

    let entry_size: usize = if rsdp.revision >= 2 && rsdp.xsdt_addr != 0 { 8 } else { 4 };
    let xsdt_virt = phys_to_virt(xsdt_phys, hhdm);
    let hdr_ptr = xsdt_virt as *const AcpiSdtHeader;
    // SAFETY: Firmware-supplied XSDT/RSDT pointer translated via HHDM.
    let hdr = unsafe { core::ptr::read_unaligned(hdr_ptr) };
    let total_len = hdr.length as usize;
    if total_len < core::mem::size_of::<AcpiSdtHeader>() {
        return;
    }
    let table_bytes = total_len - core::mem::size_of::<AcpiSdtHeader>();
    let count = table_bytes / entry_size;
    let base_entries = (xsdt_virt as usize + core::mem::size_of::<AcpiSdtHeader>()) as *const u8;

    let mut idx = 0;
    while idx < count {
        let entry_phys = if entry_size == 8 {
            // SAFETY: Bounded by `hdr.length` validated above.
            unsafe { core::ptr::read_unaligned(base_entries.add(idx * 8).cast::<u64>()) }
        } else {
            // SAFETY: Bounded by `hdr.length` validated above.
            unsafe { core::ptr::read_unaligned(base_entries.add(idx * 4).cast::<u32>()) as u64 }
        };
        if entry_phys != 0 {
            inspect_acpi_table(phys_to_virt(entry_phys, hhdm), profile);
        }
        idx += 1;
    }
}

fn inspect_acpi_table(table_virt: u64, profile: &mut SavedHardwareProfile) {
    let hdr_ptr = table_virt as *const AcpiSdtHeader;
    // SAFETY: Table pointer came from validated XSDT/RSDT entry mapped via HHDM.
    let hdr = unsafe { core::ptr::read_unaligned(hdr_ptr) };
    let hdr_sz = core::mem::size_of::<AcpiSdtHeader>();
    let len = hdr.length as usize;
    if len < hdr_sz {
        return;
    }

    if &hdr.signature == b"MCFG" && len >= hdr_sz + 8 + core::mem::size_of::<McfgEntry>() {
        let entry_sz = core::mem::size_of::<McfgEntry>();
        let n_entries = (len - (hdr_sz + 8)) / entry_sz;
        let mut s = 0usize;
        while s < n_entries && s < MAX_PCIE_SEGMENTS {
            let entry_ptr = (table_virt as usize + hdr_sz + 8 + s * entry_sz) as *const McfgEntry;
            // SAFETY: Checked table length above.
            let entry = unsafe { core::ptr::read_unaligned(entry_ptr) };
            register_segment(
                profile,
                PciSegmentDesc {
                    ecam_base: entry.base_address,
                    segment_group: entry.pci_segment,
                    start_bus: entry.start_bus,
                    end_bus: entry.end_bus,
                    active: 1,
                    _pad: [0; 3],
                },
            );
            s += 1;
        }
    } else if &hdr.signature == b"APIC" && len >= hdr_sz + 8 {
        let lapic_ptr = (table_virt as usize + hdr_sz) as *const u32;
        // SAFETY: Checked table length above.
        let lapic = unsafe { core::ptr::read_unaligned(lapic_ptr) } as u64;
        if profile.intc_base == 0 && lapic != 0 {
            profile.intc_base = lapic;
        }
        let mut off = hdr_sz + 8;
        let mut cpus = 0u16;
        let tbl_ptr = table_virt as *const u8;
        while off + 2 <= len {
            let rtype = unsafe { *tbl_ptr.add(off) };
            let rlen = unsafe { *tbl_ptr.add(off + 1) } as usize;
            if rlen < 2 || off + rlen > len {
                break;
            }
            match rtype {
                0 if rlen >= 8 => {
                    if (unsafe { core::ptr::read_unaligned(tbl_ptr.add(off + 4).cast::<u32>()) } & 3) != 0 {
                        cpus = cpus.saturating_add(1);
                    }
                }
                9 if rlen >= 16 => {
                    if (unsafe { core::ptr::read_unaligned(tbl_ptr.add(off + 8).cast::<u32>()) } & 3) != 0 {
                        cpus = cpus.saturating_add(1);
                    }
                }
                11 if rlen >= 80 => {
                    if (unsafe { core::ptr::read_unaligned(tbl_ptr.add(off + 12).cast::<u32>()) } & 1) != 0 {
                        cpus = cpus.saturating_add(1);
                    }
                }
                12 if rlen >= 24 && profile.intc_base == 0 => {
                    profile.intc_base = unsafe { core::ptr::read_unaligned(tbl_ptr.add(off + 8).cast::<u64>()) };
                }
                24 if rlen >= 36 => {
                    if (unsafe { core::ptr::read_unaligned(tbl_ptr.add(off + 4).cast::<u32>()) } & 1) != 0 {
                        cpus = cpus.saturating_add(1);
                    }
                }
                _ => {}
            }
            off += rlen;
        }
        if cpus > 0 {
            profile.smp_cpu_count = cpus.min(255) as u8;
        }
    } else if &hdr.signature == b"HPET" && len >= hdr_sz + 20 {
        let hpet_ptr = (table_virt as usize + hdr_sz + 8) as *const u64;
        // SAFETY: Checked table length above.
        let hpet = unsafe { core::ptr::read_unaligned(hpet_ptr) };
        if profile.timer_base == 0 && hpet != 0 {
            profile.timer_base = hpet;
        }
    }
}

/// Optional dynamic serial console discovery via ACPI SPCR (zero hardcoded UART address).
pub fn discover_spcr_serial(rsdp_phys: u64, hhdm: u64) -> (u8, u64) {
    if rsdp_phys == 0 {
        return (0, 0);
    }
    let rsdp_ptr = phys_to_virt(rsdp_phys, hhdm) as *const AcpiRsdp;
    // SAFETY: Validated RSDP from Limine.
    let rsdp = unsafe { core::ptr::read_unaligned(rsdp_ptr) };
    if &rsdp.signature != b"RSD PTR " || !verify_acpi_checksum(rsdp_ptr.cast::<u8>(), 20) {
        return (0, 0);
    }
    let xsdt_phys = if rsdp.revision >= 2 && rsdp.xsdt_addr != 0 { rsdp.xsdt_addr } else { rsdp.rsdt_addr as u64 };
    if xsdt_phys == 0 {
        return (0, 0);
    }
    let entry_size: usize = if rsdp.revision >= 2 && rsdp.xsdt_addr != 0 { 8 } else { 4 };
    let xsdt_virt = phys_to_virt(xsdt_phys, hhdm);
    // SAFETY: Reading XSDT header via HHDM.
    let hdr = unsafe { core::ptr::read_unaligned(xsdt_virt as *const AcpiSdtHeader) };
    let hdr_sz = core::mem::size_of::<AcpiSdtHeader>();
    if (hdr.length as usize) < hdr_sz {
        return (0, 0);
    }
    let count = (hdr.length as usize - hdr_sz) / entry_size;
    let entries = (xsdt_virt as usize + hdr_sz) as *const u8;
    let mut i = 0;
    while i < count {
        let ep = if entry_size == 8 {
            // SAFETY: Bounded by `count`.
            unsafe { core::ptr::read_unaligned(entries.add(i * 8).cast::<u64>()) }
        } else {
            // SAFETY: Bounded by `count`.
            unsafe { core::ptr::read_unaligned(entries.add(i * 4).cast::<u32>()) as u64 }
        };
        if ep != 0 {
            let tv = phys_to_virt(ep, hhdm);
            // SAFETY: Valid ACPI table entry.
            let th = unsafe { core::ptr::read_unaligned(tv as *const AcpiSdtHeader) };
            if &th.signature == b"SPCR" && (th.length as usize) >= 52 {
                // SAFETY: Checked table length >= 52.
                let space = unsafe { *((tv as usize + 40) as *const u8) };
                let addr = unsafe { core::ptr::read_unaligned((tv as usize + 44) as *const u64) };
                if addr != 0 {
                    return (if space == 0 { 1 } else { 2 }, addr);
                }
            }
        }
        i += 1;
    }
    (0, 0)
}

#[derive(Clone, Copy)]
struct FdtScope {
    addr_cells: u32,
    size_cells: u32,
    child_addr_cells: u32,
    child_size_cells: u32,
    is_cpu: bool,
    is_pcie: bool,
    is_intc: bool,
    is_timer: bool,
    reg_base: u64,
    reg_size: u64,
    bus_start: u8,
    bus_end: u8,
}

impl FdtScope {
    const fn empty() -> Self {
        Self {
            addr_cells: 2,
            size_cells: 2,
            child_addr_cells: 2,
            child_size_cells: 1,
            is_cpu: false,
            is_pcie: false,
            is_intc: false,
            is_timer: false,
            reg_base: 0,
            reg_size: 0,
            bus_start: 0,
            bus_end: 255,
        }
    }
}

fn read_be_cells(ptr: *const u8, off: usize, cells: u32) -> u64 {
    if cells == 0 {
        return 0;
    }
    if cells == 1 {
        // SAFETY: Bounds checked by caller.
        return u32::from_be(unsafe { core::ptr::read_unaligned(ptr.add(off).cast::<u32>()) }) as u64;
    }
    let mut val = 0u64;
    let mut c = cells.saturating_sub(2);
    while c < cells {
        // SAFETY: Bounds checked by caller.
        let w = u32::from_be(unsafe { core::ptr::read_unaligned(ptr.add(off + (c as usize) * 4).cast::<u32>()) });
        val = (val << 32) | (w as u64);
        c += 1;
    }
    val
}

/// Big-endian Flattened Device Tree (DTB) scanner for ARM64 & RISC-V 64.
fn parse_fdt(dtb_virt: u64, profile: &mut SavedHardwareProfile) {
    let hdr_ptr = dtb_virt as *const FdtHeader;
    // SAFETY: `dtb_virt` comes directly from boot firmware handoff.
    let hdr = unsafe { core::ptr::read_unaligned(hdr_ptr) };
    if u32::from_be(hdr.magic_be) != FDT_MAGIC {
        return;
    }

    let struct_off = u32::from_be(hdr.off_dt_struct_be) as usize;
    let struct_size = u32::from_be(hdr.size_dt_struct_be) as usize;
    let str_off = u32::from_be(hdr.off_dt_strings_be) as usize;
    let base = dtb_virt as usize;
    let mut cursor = 0usize;
    let mut scopes = [FdtScope::empty(); 16];
    let mut depth = 0usize;
    let mut cpu_cnt = 0u16;

    while cursor + 4 <= struct_size {
        let tok_ptr = (base + struct_off + cursor) as *const u32;
        // SAFETY: Bounded by `struct_size` from DTB header.
        let tok = u32::from_be(unsafe { core::ptr::read_unaligned(tok_ptr) });
        cursor += 4;
        match tok {
            FDT_BEGIN_NODE => {
                let (pa, ps) = if depth > 0 {
                    (scopes[depth - 1].child_addr_cells, scopes[depth - 1].child_size_cells)
                } else {
                    (2, 2)
                };
                if depth < scopes.len() {
                    let mut sc = FdtScope::empty();
                    sc.addr_cells = pa;
                    sc.size_cells = ps;
                    scopes[depth] = sc;
                    depth += 1;
                }
                cursor = skip_cstr_aligned(base + struct_off, cursor, struct_size);
            }
            FDT_END_NODE => {
                if depth > 0 {
                    depth -= 1;
                    let sc = scopes[depth];
                    if sc.is_cpu {
                        cpu_cnt = cpu_cnt.saturating_add(1);
                    }
                    if sc.is_pcie && sc.reg_base != 0 {
                        let ebus = if sc.reg_size >= 0x10_0000 {
                            let max_b = (sc.reg_size >> 20).saturating_sub(1).min(255) as u8;
                            sc.bus_end.min(max_b)
                        } else {
                            sc.bus_end
                        };
                        register_segment(
                            profile,
                            PciSegmentDesc {
                                ecam_base: sc.reg_base,
                                segment_group: profile.segment_count as u16,
                                start_bus: sc.bus_start,
                                end_bus: ebus,
                                active: 1,
                                _pad: [0; 3],
                            },
                        );
                    }
                    if sc.is_intc && sc.reg_base != 0 && profile.intc_base == 0 {
                        profile.intc_base = sc.reg_base;
                    }
                    if sc.is_timer && sc.reg_base != 0 && profile.timer_base == 0 {
                        profile.timer_base = sc.reg_base;
                    }
                }
            }
            FDT_PROP => {
                if cursor + 8 > struct_size {
                    break;
                }
                // SAFETY: Bounds checked above.
                let prop_len = u32::from_be(unsafe {
                    core::ptr::read_unaligned((base + struct_off + cursor) as *const u32)
                }) as usize;
                let name_off = u32::from_be(unsafe {
                    core::ptr::read_unaligned((base + struct_off + cursor + 4) as *const u32)
                }) as usize;
                cursor += 8;
                if cursor + prop_len > struct_size {
                    break;
                }
                let val_ptr = (base + struct_off + cursor) as *const u8;
                let name_ptr = (base + str_off + name_off) as *const u8;
                if depth > 0 {
                    let top = &mut scopes[depth - 1];
                    if cstr_eq(name_ptr, b"#address-cells") && prop_len == 4 {
                        top.child_addr_cells = u32::from_be(unsafe { core::ptr::read_unaligned(val_ptr.cast::<u32>()) }).clamp(1, 4);
                    } else if cstr_eq(name_ptr, b"#size-cells") && prop_len == 4 {
                        top.child_size_cells = u32::from_be(unsafe { core::ptr::read_unaligned(val_ptr.cast::<u32>()) }).min(4);
                    } else if cstr_eq(name_ptr, b"device_type") {
                        let slice = unsafe { core::slice::from_raw_parts(val_ptr, prop_len) };
                        if contains_subslice(slice, b"cpu") {
                            top.is_cpu = true;
                        } else if contains_subslice(slice, b"pci") {
                            top.is_pcie = true;
                        }
                    } else if cstr_eq(name_ptr, b"reg") {
                        let need = ((top.addr_cells + top.size_cells) as usize) * 4;
                        if need > 0 && prop_len >= need {
                            top.reg_base = read_be_cells(val_ptr, 0, top.addr_cells);
                            top.reg_size = read_be_cells(val_ptr, (top.addr_cells as usize) * 4, top.size_cells);
                        }
                    } else if cstr_eq(name_ptr, b"bus-range") && prop_len == 8 {
                        let b0 = u32::from_be(unsafe { core::ptr::read_unaligned(val_ptr.cast::<u32>()) });
                        let b1 = u32::from_be(unsafe { core::ptr::read_unaligned(val_ptr.add(4).cast::<u32>()) });
                        top.bus_start = b0.min(255) as u8;
                        top.bus_end = b1.min(255) as u8;
                    } else if cstr_eq(name_ptr, b"compatible") {
                        // SAFETY: Bounded by `prop_len`.
                        let slice = unsafe { core::slice::from_raw_parts(val_ptr, prop_len) };
                        if contains_subslice(slice, b"pci-host-ecam") {
                            top.is_pcie = true;
                        }
                        if contains_subslice(slice, b"gic") || contains_subslice(slice, b"plic") {
                            top.is_intc = true;
                        }
                        if contains_subslice(slice, b"clint") || contains_subslice(slice, b"arch_timer") {
                            top.is_timer = true;
                        }
                    }
                }
                cursor = (cursor + prop_len + 3) & !3;
            }
            FDT_NOP => {}
            FDT_END => break,
            _ => break,
        }
    }
    if cpu_cnt > 0 && profile.smp_cpu_count <= 1 {
        profile.smp_cpu_count = cpu_cnt.min(255) as u8;
    }
}

fn skip_cstr_aligned(base: usize, mut cursor: usize, max: usize) -> usize {
    while cursor < max {
        // SAFETY: Bounded by `max`.
        let b = unsafe { *((base + cursor) as *const u8) };
        cursor += 1;
        if b == 0 {
            break;
        }
    }
    (cursor + 3) & !3
}

fn cstr_eq(ptr: *const u8, target: &[u8]) -> bool {
    let mut i = 0;
    while i < target.len() {
        // SAFETY: Reads null-terminated string inside FDT strings block.
        let b = unsafe { *ptr.add(i) };
        if b != target[i] {
            return false;
        }
        i += 1;
    }
    // SAFETY: Checks terminating NUL byte.
    unsafe { *ptr.add(target.len()) == 0 }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let mut i = 0;
    while i + needle.len() <= haystack.len() {
        if &haystack[i..i + needle.len()] == needle {
            return true;
        }
        i += 1;
    }
    false
}

/// Generic PCIe Class/Subclass/ProgIF classification (zero vendor/device ID tables).
pub fn classify_pcie(class_code: u8, subclass: u8, prog_if: u8) -> DeviceClass {
    match (class_code, subclass, prog_if) {
        (0x01, 0x08, 0x02) => DeviceClass::StorageNvme,
        (0x01, 0x06, 0x01) => DeviceClass::StorageAhci,
        (0x01, 0x09, _) => DeviceClass::StorageUfs,
        (0x0C, 0x03, 0x30) => DeviceClass::UsbXhci,
        (0x0C, 0x80, _) => DeviceClass::I2cBus,
        (0x02, 0x00, _) => DeviceClass::NetworkEth,
        (0x02, 0x80, _) => DeviceClass::NetworkWifi,
        (0x03, _, _) => DeviceClass::DisplayGpu,
        (0x04, 0x03, _) | (0x04, 0x01, _) => DeviceClass::Audio,
        (0x06, 0x04, _) => DeviceClass::PcieBridge,
        (0x08, 0x00, _) => DeviceClass::InterruptCtrl,
        _ => DeviceClass::Unknown,
    }
}

unsafe fn probe_bar_size(cfg_base: u64, off: usize, raw_lo: u32, is_64: bool) -> u64 {
    let orig_cmd = unsafe { hal::mmio_read32(cfg_base, 0x04) };
    unsafe { hal::mmio_write32(cfg_base, 0x04, orig_cmd & !0x0003) };
    let raw_hi = if is_64 { unsafe { hal::mmio_read32(cfg_base, off + 4) } } else { 0 };
    unsafe { hal::mmio_write32(cfg_base, off, 0xFFFF_FFFF) };
    if is_64 {
        unsafe { hal::mmio_write32(cfg_base, off + 4, 0xFFFF_FFFF) };
    }
    let m_lo = unsafe { hal::mmio_read32(cfg_base, off) };
    let m_hi = if is_64 { unsafe { hal::mmio_read32(cfg_base, off + 4) } } else { 0xFFFF_FFFF };
    unsafe { hal::mmio_write32(cfg_base, off, raw_lo) };
    if is_64 {
        unsafe { hal::mmio_write32(cfg_base, off + 4, raw_hi) };
    }
    unsafe { hal::mmio_write32(cfg_base, 0x04, orig_cmd) };
    if is_64 {
        let mask64 = ((m_hi as u64) << 32) | ((m_lo & 0xFFFF_FFF0) as u64);
        if mask64 == 0 || mask64 == u64::MAX { 0x1000 } else { (!mask64).wrapping_add(1).clamp(0x1000, 0x4000_0000) }
    } else {
        let mask32 = m_lo & 0xFFFF_FFF0;
        if mask32 == 0 || mask32 == 0xFFFF_FFF0 { 0x1000 } else { ((!mask32).wrapping_add(1) as u64).clamp(0x1000, 0x4000_0000) }
    }
}

/// Scans one PCIe ECAM segment across `start_bus..=end_bus` strictly using dynamic base.
fn scan_pcie_segment(
    seg: PciSegmentDesc,
    hhdm: u64,
    fb_phys: u64,
    fb_size: u64,
    profile: &mut SavedHardwareProfile,
) {
    if seg.active == 0 || seg.ecam_base == 0 || seg.start_bus > seg.end_bus {
        return;
    }
    let ecam_virt = phys_to_virt(seg.ecam_base, hhdm);
    let mut bus = seg.start_bus;
    loop {
        let mut dev: u8 = 0;
        while dev < 32 {
            let mut func: u8 = 0;
            while func < 8 {
                if (profile.node_count as usize) >= MAX_HARDWARE_NODES {
                    return;
                }
                let bus_off = bus.saturating_sub(seg.start_bus) as u64;
                let cfg_base = ecam_virt
                    .wrapping_add(bus_off << 20)
                    .wrapping_add((dev as u64) << 15)
                    .wrapping_add((func as u64) << 12);
                // SAFETY: `ecam_base` comes dynamically from ACPI MCFG or DTB.
                let id_reg = unsafe { hal::mmio_read32(cfg_base, 0x00) };
                if id_reg == 0xFFFF_FFFF || id_reg == 0 {
                    if func == 0 {
                        break;
                    }
                    func += 1;
                    continue;
                }
                let class_reg = unsafe { hal::mmio_read32(cfg_base, 0x08) };
                let class_code = ((class_reg >> 24) & 0xFF) as u8;
                let subclass = ((class_reg >> 16) & 0xFF) as u8;
                let prog_if = ((class_reg >> 8) & 0xFF) as u8;
                let logical = classify_pcie(class_code, subclass, prog_if);

                let idx = profile.node_count as usize;
                let mut node = HardwareNode::empty();
                node.bus = bus;
                node.device = dev;
                node.function = func;
                node.class_code = class_code;
                node.subclass = subclass;
                node.prog_if = prog_if;
                node.logical_class = logical;
                node.segment_group = seg.segment_group;
                node.present = 1;

                let hdr_type = (unsafe { hal::mmio_read32(cfg_base, 0x0C) } >> 16) & 0xFF;
                if (hdr_type & 0x7F) == 0 {
                    let mut bar_idx = 0usize;
                    while bar_idx < MAX_MMIO_BARS {
                        let off = 0x10 + bar_idx * 4;
                        let raw = unsafe { hal::mmio_read32(cfg_base, off) };
                        if raw != 0 && (raw & 1) == 0 {
                            let is_64 = ((raw >> 1) & 0b11) == 0b10;
                            let prefetch = ((raw >> 3) & 1) as u8;
                            let mut addr = (raw & 0xFFFF_FFF0) as u64;
                            if is_64 && bar_idx + 1 < MAX_MMIO_BARS {
                                let hi = unsafe { hal::mmio_read32(cfg_base, off + 4) } as u64;
                                addr |= hi << 32;
                            }
                            if addr != 0 {
                                let bar_sz = if class_code == 0x03 && fb_phys != 0 && addr == fb_phys {
                                    fb_size.max(0x10000)
                                } else {
                                    // SAFETY: Probing BAR size with command decode temporarily gated & restored.
                                    unsafe { probe_bar_size(cfg_base, off, raw, is_64) }
                                };
                                let bslot = node.bar_count as usize;
                                if bslot < MAX_MMIO_BARS {
                                    node.bars[bslot] = MmioBar {
                                        phys_addr: addr,
                                        size: bar_sz,
                                        is_prefetchable: prefetch,
                                        is_64bit: if is_64 { 1 } else { 0 },
                                        active: 1,
                                        _pad: 0,
                                    };
                                    node.bar_count += 1;
                                }
                            }
                            if is_64 {
                                bar_idx += 2;
                                continue;
                            }
                        }
                        bar_idx += 1;
                    }
                }

                let irq_reg = unsafe { hal::mmio_read32(cfg_base, 0x3C) };
                node.irq_vector = irq_reg & 0xFF;

                let primary_bar = node.bars[0];
                node.cap = capability::mint_for_node(
                    idx as u16,
                    logical,
                    primary_bar.phys_addr,
                    primary_bar.size,
                    node.irq_vector,
                    CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT | CapPerm::IRQ_WAIT,
                );
                profile.nodes[idx] = node;
                profile.node_count += 1;

                if func == 0 && (hdr_type & 0x80) == 0 {
                    break;
                }
                func += 1;
            }
            dev += 1;
        }
        if bus == seg.end_bus {
            break;
        }
        bus = bus.wrapping_add(1);
    }
}
