//! Pure `#![no_std]` Zero-Knowledge Firmware & Hardware Scanner for `abanto-loader`.
//! Parses ACPI RSDP/XSDT/RSDT (`MCFG`, `APIC` + MADT SMP cores, `HPET`, `SPCR`) and
//! big-endian Devicetree (DTB/FDT), enumerates PCIe ECAM strictly by Class/Subclass/ProgIF,
//! and seals an `AHWP9` `SavedHardwareProfile` prior to `AKB9-IR` native synthesis.

use abanto_abi::{
    BootHandoff, DeviceClass, HardwareNode, IsaKind, MmioBar, SavedHardwareProfile,
    MAX_HARDWARE_NODES,
};
use core::ptr::{read_unaligned, read_volatile, write_volatile};

#[repr(C, packed)]
struct RsdpV1 {
    signature: [u8; 8],
    checksum: u8,
    oem_id: [u8; 6],
    revision: u8,
    rsdt_address: u32,
}

#[repr(C, packed)]
struct RsdpV2 {
    v1: RsdpV1,
    length: u32,
    xsdt_address: u64,
    extended_checksum: u8,
    _reserved: [u8; 3],
}

#[repr(C, packed)]
struct AcpiSdtHeader {
    signature: [u8; 4],
    length: u32,
    revision: u8,
    checksum: u8,
    oem_id: [u8; 6],
    oem_table_id: [u8; 8],
    oem_revision: u32,
    creator_id: u32,
    creator_revision: u32,
}

#[repr(C, packed)]
struct Gas {
    address_space_id: u8, // 0 = System Memory (MMIO), 1 = System I/O
    register_bit_width: u8,
    register_bit_offset: u8,
    access_size: u8,
    address: u64,
}

fn acpi_checksum_ok(ptr: *const u8, len: usize) -> bool {
    if ptr.is_null() || len == 0 || len > 1024 * 1024 {
        return false;
    }
    let mut sum: u8 = 0;
    let mut i = 0usize;
    while i < len {
        // SAFETY: Caller verified ACPI table physical range under UEFI identity map.
        sum = sum.wrapping_add(unsafe { *ptr.add(i) });
        i += 1;
    }
    sum == 0
}

fn classify_pci(class_code: u8, subclass: u8, prog_if: u8) -> DeviceClass {
    match (class_code, subclass, prog_if) {
        (0x01, 0x08, _) => DeviceClass::StorageNvme,
        (0x01, 0x06, _) => DeviceClass::StorageAhci,
        (0x01, 0x09, _) => DeviceClass::StorageUfs,
        (0x0C, 0x03, 0x30) => DeviceClass::UsbXhci,
        (0x0C, 0x03, _) => DeviceClass::UsbHid,
        (0x02, 0x00, _) => DeviceClass::NetworkEth,
        (0x02, 0x80, _) => DeviceClass::NetworkWifi,
        (0x03, _, _) => DeviceClass::DisplayGpu,
        (0x04, 0x03, _) | (0x04, 0x01, _) => DeviceClass::Audio,
        (0x0C, 0x80, _) => DeviceClass::I2cBus,
        (0x08, 0x00, _) => DeviceClass::InterruptCtrl,
        (0x08, 0x02, _) => DeviceClass::Timer,
        (0x06, 0x04, _) | (0x06, 0x00, _) => DeviceClass::PcieBridge,
        _ => DeviceClass::Unknown,
    }
}

#[inline]
unsafe fn mmio_read_u32(addr: u64) -> u32 {
    // SAFETY: Caller guarantees identity-mapped readable ECAM/MMIO address.
    unsafe { read_volatile(addr as *const u32) }
}

fn parse_madt_subtables(tbl_ptr: *const u8, tlen: usize, hdr_size: usize, prof: &mut SavedHardwareProfile) {
    // MADT header has 8 bytes after AcpiSdtHeader (lapic_addr + flags).
    let mut off = hdr_size + 8;
    let mut cpu_cnt: u16 = 0;
    while off + 2 <= tlen {
        // SAFETY: Bounds checked against `tlen`.
        let rtype = unsafe { *tbl_ptr.add(off) };
        let rlen = unsafe { *tbl_ptr.add(off + 1) } as usize;
        if rlen < 2 || off + rlen > tlen {
            break;
        }
        match rtype {
            0 if rlen >= 8 => {
                // Processor Local APIC: flags at +4
                let flags = unsafe { read_unaligned(tbl_ptr.add(off + 4).cast::<u32>()) };
                if (flags & 0x3) != 0 {
                    cpu_cnt = cpu_cnt.saturating_add(1);
                }
            }
            9 if rlen >= 16 => {
                // Processor Local x2APIC: flags at +8
                let flags = unsafe { read_unaligned(tbl_ptr.add(off + 8).cast::<u32>()) };
                if (flags & 0x3) != 0 {
                    cpu_cnt = cpu_cnt.saturating_add(1);
                }
            }
            11 if rlen >= 80 => {
                // ARM64 GICC: flags at +12
                let flags = unsafe { read_unaligned(tbl_ptr.add(off + 12).cast::<u32>()) };
                if (flags & 0x1) != 0 {
                    cpu_cnt = cpu_cnt.saturating_add(1);
                }
            }
            12 if rlen >= 24 && prof.intc_base == 0 => {
                // ARM64 GICD: Physical Base Address at +8
                prof.intc_base = unsafe { read_unaligned(tbl_ptr.add(off + 8).cast::<u64>()) };
            }
            24 if rlen >= 36 => {
                // RISC-V RINTC: flags at +4
                let flags = unsafe { read_unaligned(tbl_ptr.add(off + 4).cast::<u32>()) };
                if (flags & 0x1) != 0 {
                    cpu_cnt = cpu_cnt.saturating_add(1);
                }
            }
            _ => {}
        }
        off += rlen;
    }
    if cpu_cnt > 0 {
        prof.smp_cpu_count = cpu_cnt.min(255) as u8;
    }
}

fn parse_acpi_tables(rsdp_phys: u64, handoff: &mut BootHandoff, prof: &mut SavedHardwareProfile) {
    if rsdp_phys == 0 {
        return;
    }
    let rsdp_ptr = rsdp_phys as *const u8;
    // SAFETY: `rsdp_phys` comes directly from UEFI Configuration Table.
    let v1: RsdpV1 = unsafe { read_unaligned(rsdp_ptr.cast::<RsdpV1>()) };
    if &v1.signature != b"RSD PTR " || !acpi_checksum_ok(rsdp_ptr, 20) {
        return;
    }

    let (use_xsdt, root_phys) = if v1.revision >= 2 {
        let v2: RsdpV2 = unsafe { read_unaligned(rsdp_ptr.cast::<RsdpV2>()) };
        let v2_len = v2.length as usize;
        if v2_len >= 36 && acpi_checksum_ok(rsdp_ptr, v2_len) && v2.xsdt_address != 0 {
            (true, v2.xsdt_address)
        } else {
            (false, v1.rsdt_address as u64)
        }
    } else {
        (false, v1.rsdt_address as u64)
    };
    if root_phys == 0 {
        return;
    }

    let hdr_size = core::mem::size_of::<AcpiSdtHeader>();
    let root_hdr: AcpiSdtHeader = unsafe { read_unaligned((root_phys as *const u8).cast::<AcpiSdtHeader>()) };
    let root_len = root_hdr.length as usize;
    if root_len < hdr_size || !acpi_checksum_ok(root_phys as *const u8, root_len) {
        return;
    }
    let entry_size = if use_xsdt { 8usize } else { 4usize };
    let count = (root_len - hdr_size) / entry_size;

    let mut i = 0usize;
    while i < count {
        let ent_addr = root_phys + (hdr_size + i * entry_size) as u64;
        let tbl_phys = if use_xsdt {
            unsafe { read_unaligned(ent_addr as *const u64) }
        } else {
            unsafe { read_unaligned(ent_addr as *const u32) as u64 }
        };
        if tbl_phys == 0 {
            i += 1;
            continue;
        }
        let tbl_ptr = tbl_phys as *const u8;
        let th: AcpiSdtHeader = unsafe { read_unaligned(tbl_ptr.cast::<AcpiSdtHeader>()) };
        let tlen = th.length as usize;
        if tlen < hdr_size || !acpi_checksum_ok(tbl_ptr, tlen) {
            i += 1;
            continue;
        }

        if &th.signature == b"MCFG" && tlen >= hdr_size + 8 + 16 {
            prof.ecam_base = unsafe { read_unaligned(tbl_ptr.add(hdr_size + 8).cast::<u64>()) };
        } else if &th.signature == b"APIC" && tlen >= hdr_size + 8 {
            let lapic = unsafe { read_unaligned(tbl_ptr.add(hdr_size).cast::<u32>()) } as u64;
            if lapic != 0 {
                prof.intc_base = lapic;
            }
            parse_madt_subtables(tbl_ptr, tlen, hdr_size, prof);
        } else if &th.signature == b"HPET" && tlen >= hdr_size + 16 {
            let gas: Gas = unsafe { read_unaligned(tbl_ptr.add(hdr_size + 4).cast::<Gas>()) };
            if gas.address != 0 {
                prof.timer_base = gas.address;
            }
        } else if &th.signature == b"SPCR" && tlen >= 52 {
            let gas: Gas = unsafe { read_unaligned(tbl_ptr.add(40).cast::<Gas>()) };
            if gas.address != 0 {
                handoff.serial_addr_space = if gas.address_space_id == 0 {
                    1
                } else if gas.address_space_id == 1 {
                    2
                } else {
                    0
                };
                handoff.serial_base = gas.address;
            }
        }
        i += 1;
    }
}

fn scan_dtb_basic(dtb_phys: u64, prof: &mut SavedHardwareProfile) {
    if dtb_phys == 0 {
        return;
    }
    let ptr = dtb_phys as *const u8;
    // FDT magic = 0xD00D_FEED (big-endian)
    let magic = u32::from_be(unsafe { read_unaligned(ptr.cast::<u32>()) });
    if magic != 0xD00D_FEED {
        return;
    }
    let totalsize = u32::from_be(unsafe { read_unaligned(ptr.add(4).cast::<u32>()) }) as usize;
    let off_struct = u32::from_be(unsafe { read_unaligned(ptr.add(8).cast::<u32>()) }) as usize;
    if totalsize < 40 || off_struct >= totalsize || totalsize > 2 * 1024 * 1024 {
        return;
    }
    let mut cur = off_struct;
    let mut cpus: u16 = 0;
    while cur + 4 <= totalsize {
        let tok = u32::from_be(unsafe { read_unaligned(ptr.add(cur).cast::<u32>()) });
        cur += 4;
        match tok {
            1 => {
                // FDT_BEGIN_NODE: NUL-terminated name padded to 4 bytes
                let name_start = cur;
                while cur < totalsize && unsafe { *ptr.add(cur) } != 0 {
                    cur += 1;
                }
                let name_len = cur - name_start;
                if name_len >= 4 {
                    let s = unsafe { core::slice::from_raw_parts(ptr.add(name_start), name_len) };
                    if s.starts_with(b"cpu@") {
                        cpus = cpus.saturating_add(1);
                    }
                }
                cur = ((cur + 1) + 3) & !3;
            }
            2 | 4 => {}
            3 => {
                if cur + 8 > totalsize {
                    break;
                }
                let len = u32::from_be(unsafe { read_unaligned(ptr.add(cur).cast::<u32>()) }) as usize;
                cur += 8 + ((len + 3) & !3);
            }
            9 => break,
            _ => break,
        }
    }
    if cpus > 0 && prof.smp_cpu_count <= 1 {
        prof.smp_cpu_count = cpus.min(255) as u8;
    }
}

fn scan_pcie_ecam(prof: &mut SavedHardwareProfile) {
    let ecam = prof.ecam_base;
    if ecam == 0 {
        return;
    }
    let mut bus: u8 = 0;
    while bus < 8 {
        let mut dev: u8 = 0;
        while dev < 32 {
            let mut func: u8 = 0;
            while func < 8 {
                if (prof.node_count as usize) >= MAX_HARDWARE_NODES {
                    return;
                }
                let cfg = ecam
                    .wrapping_add((bus as u64) << 20)
                    .wrapping_add((dev as u64) << 15)
                    .wrapping_add((func as u64) << 12);
                // SAFETY: Reading PCIe ECAM configuration register 0 under identity map.
                let vid_did = unsafe { mmio_read_u32(cfg) };
                if vid_did == 0xFFFF_FFFF || (vid_did & 0xFFFF) == 0xFFFF {
                    if func == 0 {
                        break;
                    }
                    func += 1;
                    continue;
                }

                let class_reg = unsafe { mmio_read_u32(cfg + 0x08) };
                let prog_if = ((class_reg >> 8) & 0xFF) as u8;
                let subclass = ((class_reg >> 16) & 0xFF) as u8;
                let class_code = ((class_reg >> 24) & 0xFF) as u8;
                let hdr_type = ((unsafe { mmio_read_u32(cfg + 0x0C) } >> 16) & 0xFF) as u8;
                let irq_reg = unsafe { mmio_read_u32(cfg + 0x3C) };
                let irq_line = (irq_reg & 0xFF) as u32;

                let mut node = HardwareNode::empty();
                node.bus = bus;
                node.device = dev;
                node.function = func;
                node.class_code = class_code;
                node.subclass = subclass;
                node.prog_if = prog_if;
                node.logical_class = classify_pci(class_code, subclass, prog_if);
                node.present = 1;
                node.irq_vector = irq_line;

                if (hdr_type & 0x7F) == 0 {
                    let bar0 = unsafe { mmio_read_u32(cfg + 0x10) };
                    if bar0 != 0 && (bar0 & 0x1) == 0 {
                        let is_64 = ((bar0 >> 1) & 0x3) == 0x2;
                        let phys = if is_64 {
                            let bar1 = unsafe { mmio_read_u32(cfg + 0x14) };
                            ((bar1 as u64) << 32) | ((bar0 & 0xFFFF_FFF0) as u64)
                        } else {
                            (bar0 & 0xFFFF_FFF0) as u64
                        };
                        node.bar_count = 1;
                        node.bars[0] = MmioBar {
                            phys_addr: phys,
                            size: 0x10000,
                            is_prefetchable: ((bar0 >> 3) & 0x1) as u8,
                            is_64bit: is_64 as u8,
                            active: 1,
                            _pad: 0,
                        };
                    }
                }

                let idx = prof.node_count as usize;
                prof.nodes[idx] = node;
                prof.node_count += 1;

                if func == 0 && (hdr_type & 0x80) == 0 {
                    break;
                }
                func += 1;
            }
            dev += 1;
        }
        bus += 1;
    }
}

/// Runs Zero-Knowledge ACPI/DTB/PCIe scan and seals an `AHWP9` `SavedHardwareProfile`.
pub fn perform_full_scan(handoff: &mut BootHandoff, isa: IsaKind) -> SavedHardwareProfile {
    let mut prof = SavedHardwareProfile::empty();
    prof.isa = isa;
    prof.smp_cpu_count = 1;
    prof.generation = 1;
    prof.fb = handoff.fb;

    if handoff.rsdp_phys != 0 {
        parse_acpi_tables(handoff.rsdp_phys, handoff, &mut prof);
        scan_pcie_ecam(&mut prof);
    }
    if handoff.dtb_phys != 0 {
        scan_dtb_basic(handoff.dtb_phys, &mut prof);
    }

    if prof.node_count == 0 && handoff.fb.phys_addr != 0 {
        let mut node = HardwareNode::empty();
        node.logical_class = DeviceClass::DisplayGpu;
        node.present = 1;
        node.bar_count = 1;
        node.bars[0] = MmioBar {
            phys_addr: handoff.fb.phys_addr,
            size: handoff.fb.size_bytes,
            is_prefetchable: 1,
            is_64bit: 1,
            active: 1,
            _pad: 0,
        };
        prof.nodes[0] = node;
        prof.node_count = 1;
    }

    prof.seal();
    prof
}

/// Emits a zero-hardcoded-address message to dynamically discovered ACPI SPCR UART.
pub fn emit_dynamic_serial(addr_space: u8, base: u64, msg: &[u8]) {
    if addr_space == 0 || base == 0 {
        return;
    }
    if addr_space == 1 {
        for &b in msg {
            // SAFETY: `base` discovered dynamically from ACPI SPCR table.
            unsafe { write_volatile(base as *mut u8, b) };
        }
    } else if addr_space == 2 {
        #[cfg(target_arch = "x86_64")]
        for &b in msg {
            let port = base as u16;
            // SAFETY: Port number discovered dynamically from ACPI SPCR table.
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
