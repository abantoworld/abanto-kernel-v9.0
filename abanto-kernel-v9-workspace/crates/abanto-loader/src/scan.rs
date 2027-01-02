//! Pure `#![no_std]` Zero-Filter Universal Hardware & Firmware Scanner (`abanto-loader`).
//! Scans ALL known, unknown (`Class 0xFF`), vendor-specific, and custom hardware across:
//! 1. Multi-Segment PCIe ECAM (bus 0..=255, BAR0..5 32/64-bit MMIO & IO probing + Cap 0x09/MSI/MSI-X)
//! 2. Unfiltered Devicetree / SoC FDT (`0xD00DFEED`) capturing every `reg` + `compatible` device
//! 3. ACPI RSDP -> XSDT/RSDT -> all SDTs (MCFG/APIC/HPET/SPCR/FACP/DSDT/SSDT/OEM) + AML `_HID`/`_CID`
//! 4. Adjacent same-kind memory map sorting & merging (`MAX_MEM_REGIONS = 128`).

use abanto_abi::{
    ct_eq_32, hmac_sha256, sha256_digest, AcpiTableSummary, BootHandoff, BusType,
    CpuTopologySummary, DeviceBarResource, DeviceCategory, DeviceClass, DeviceLifecycleState,
    DeviceResource, DiscoveryBusSource, FbInfo, HardwareNode, IsaKind, LiveDeviceRegistry, MemRegion,
    MmioBar, PciSegmentDesc, ResFlags, SavedHardwareProfile, UniversalDevice,
    UniversalDeviceSlot, AHWP9_MAGIC, LIVE_REGISTRY_MAGIC, LIVE_REGISTRY_VERSION,
    MAX_ACPI_TABLES, MAX_HARDWARE_NODES, MAX_MEM_REGIONS, MAX_MMIO_BARS, MAX_PCIE_SEGMENTS,
    MAX_UNIVERSAL_DEVICES,
};
use core::cell::UnsafeCell;
use core::ptr::{addr_of, copy_nonoverlapping, read_unaligned, write_bytes};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

static DTB_INITRD_START: AtomicU64 = AtomicU64::new(0);
static DTB_INITRD_END: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn dtb_initrd_range() -> Option<(u64, u64)> {
    let start = DTB_INITRD_START.load(Ordering::Acquire);
    let end = DTB_INITRD_END.load(Ordering::Acquire);
    if start != 0 && end > start {
        Some((start, end))
    } else {
        None
    }
}

struct ScanCell<T>(UnsafeCell<T>);
// SAFETY: Single-core bootstrap loader executes scan sequentially before SMP handoff.
unsafe impl<T> Sync for ScanCell<T> {}

const MAX_NORM_HW_OPS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum NormHwKind {
    None = 0,
    DtbClock = 1,
    DtbReset = 2,
    DtbPowerDomain = 3,
    DtbPinctrl = 4,
    AcpiPowerGate = 5,
}

#[derive(Clone, Copy)]
struct NormHwOp {
    kind: NormHwKind,
    class_code: u8,
    mmio_phys: u64,
    size: u64,
    applied: u8,
}

impl NormHwOp {
    const fn empty() -> Self {
        Self {
            kind: NormHwKind::None,
            class_code: 0xFF,
            mmio_phys: 0,
            size: 0,
            applied: 0,
        }
    }
}

static NORM_HW_OPS: ScanCell<[NormHwOp; MAX_NORM_HW_OPS]> =
    ScanCell(UnsafeCell::new([NormHwOp::empty(); MAX_NORM_HW_OPS]));
static NORM_HW_COUNT: AtomicUsize = AtomicUsize::new(0);

fn record_norm_hw_op(kind: NormHwKind, class_code: u8, mmio_phys: u64, size: u64) {
    if mmio_phys < 0x1000 || kind == NormHwKind::None {
        return;
    }
    let cnt = NORM_HW_COUNT.load(Ordering::Acquire).min(MAX_NORM_HW_OPS);
    // SAFETY: Single-core firmware discovery phase.
    let ops = unsafe { &mut *NORM_HW_OPS.0.get() };
    let mut i = 0usize;
    while i < cnt {
        if ops[i].mmio_phys == mmio_phys && ops[i].kind == kind {
            if ops[i].class_code == 0xFF && class_code != 0xFF {
                ops[i].class_code = class_code;
            }
            return;
        }
        i += 1;
    }
    if cnt < MAX_NORM_HW_OPS {
        ops[cnt] = NormHwOp {
            kind,
            class_code,
            mmio_phys,
            size: size.max(4),
            applied: 0,
        };
        NORM_HW_COUNT.store(cnt + 1, Ordering::Release);
    }
}

#[derive(Clone, Copy)]
struct DtbPhandleReg {
    phandle: u32,
    base: u64,
    size: u64,
}

impl DtbPhandleReg {
    const fn empty() -> Self {
        Self {
            phandle: 0,
            base: 0,
            size: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct DtbPendingDep {
    class_code: u8,
    clk_ph: u32,
    rst_ph: u32,
    pd_ph: u32,
    pinctrl_ph: u32,
}

impl DtbPendingDep {
    const fn empty() -> Self {
        Self {
            class_code: 0xFF,
            clk_ph: 0,
            rst_ph: 0,
            pd_ph: 0,
            pinctrl_ph: 0,
        }
    }
}

#[repr(C, align(8))]
struct DtbWorkArea {
    scopes: [DtbNodeScope; 16],
    aliases: [DtbAlias; 8],
    serials: [DtbSerialCand; 8],
    phandles: [DtbPhandleReg; 64],
    deps: [DtbPendingDep; 64],
}

static DTB_WORK: ScanCell<DtbWorkArea> = ScanCell(UnsafeCell::new(DtbWorkArea {
    scopes: [DtbNodeScope::empty(); 16],
    aliases: [DtbAlias::empty(); 8],
    serials: [DtbSerialCand::empty(); 8],
    phandles: [DtbPhandleReg::empty(); 64],
    deps: [DtbPendingDep::empty(); 64],
}));

#[repr(C, align(8))]
struct ScratchProfileBss([u8; core::mem::size_of::<SavedHardwareProfile>()]);

static SCRATCH_PROF_BSS: ScanCell<ScratchProfileBss> =
    ScanCell(UnsafeCell::new(ScratchProfileBss([0u8; core::mem::size_of::<SavedHardwareProfile>()])));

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
struct McfgAlloc {
    base_address: u64,
    pci_segment_group: u16,
    start_bus: u8,
    end_bus: u8,
    reserved: u32,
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
    if ptr.is_null() || len == 0 || len > 2 * 1024 * 1024 {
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

#[inline]
fn alloc_universal_device(handoff: &mut BootHandoff) -> Option<&mut UniversalDevice> {
    let idx = handoff.device_count as usize;
    if idx >= MAX_UNIVERSAL_DEVICES {
        return None;
    }
    handoff.devices[idx] = UniversalDevice::empty();
    handoff.device_count = (idx + 1) as u32;
    Some(&mut handoff.devices[idx])
}

fn mirror_to_profile(prof: &mut SavedHardwareProfile, udev: &UniversalDevice, logical: DeviceClass) {
    let nidx = prof.node_count as usize;
    if nidx >= MAX_HARDWARE_NODES {
        return;
    }
    let mut node = HardwareNode::empty();
    node.bus = udev.bus;
    node.device = udev.device;
    node.function = udev.function;
    node.class_code = udev.class_code;
    node.subclass = udev.subclass;
    node.prog_if = udev.prog_if;
    node.logical_class = logical;
    node.present = udev.present;
    node.segment_group = udev.segment_group;
    node.irq_vector = udev.irq_line;
    let bcnt = (udev.bar_count as usize).min(MAX_MMIO_BARS);
    let mut b = 0usize;
    while b < bcnt {
        let r = udev.bars[b];
        if r.active != 0 {
            let slot = node.bar_count as usize;
            if slot < MAX_MMIO_BARS {
                node.bars[slot] = MmioBar {
                    phys_addr: r.phys_addr,
                    size: r.size,
                    is_prefetchable: r.is_prefetchable,
                    is_64bit: r.is_64bit,
                    active: 1,
                    _pad: r.is_io,
                };
                node.bar_count += 1;
            }
        }
        b += 1;
    }
    prof.nodes[nidx] = node;
    prof.node_count += 1;
}

fn classify_pci(class_code: u8, subclass: u8, prog_if: u8) -> DeviceClass {
    if class_code == 0xFF {
        return DeviceClass::Unknown;
    }
    match (class_code, subclass, prog_if) {
        (0x01, 0x08, _) => DeviceClass::StorageNvme,
        (0x01, 0x06, _) => DeviceClass::StorageAhci,
        (0x01, 0x09, _) => DeviceClass::StorageUfs,
        (0x08, 0x05, _) => DeviceClass::StorageUfs, // SD/eMMC Host Controller (SDHCI)
        (0x0C, 0x03, 0x30) => DeviceClass::UsbXhci,
        (0x0C, 0x03, _) => DeviceClass::UsbHid,
        (0x09, _, _) => DeviceClass::UsbHid,
        (0x02, 0x00, _) => DeviceClass::NetworkEth,
        (0x02, 0x80, _) => DeviceClass::NetworkWifi,
        (0x03, _, _) => DeviceClass::DisplayGpu,
        (0x04, 0x03, _) | (0x04, 0x01, _) => DeviceClass::Audio,
        (0x0C, 0x80, _) | (0x0C, 0x05, _) => DeviceClass::I2cBus,
        (0x08, 0x00, _) => DeviceClass::InterruptCtrl,
        (0x08, 0x02, _) => DeviceClass::Timer,
        (0x06, 0x04, _) | (0x06, 0x00, _) => DeviceClass::PcieBridge,
        _ => DeviceClass::Unknown,
    }
}

fn classify_compat_triplet(compat: &[u8]) -> (DeviceClass, u8, u8, u8) {
    if slice_contains_any(
        compat,
        &[b"arm,gic", b"riscv,plic", b"sifive,plic", b"intc", b"interrupt-controller"],
    ) {
        (DeviceClass::InterruptCtrl, 0x08, 0x00, 0x00)
    } else if slice_contains_any(
        compat,
        &[b"riscv,clint", b"sifive,clint", b"armv8-timer", b"armv7-timer", b"timer"],
    ) {
        (DeviceClass::Timer, 0x08, 0x02, 0x00)
    } else if slice_contains_any(compat, &[b"pci-host-ecam", b"pci-host-cam", b"pcie"]) {
        (DeviceClass::PcieBridge, 0x06, 0x04, 0x00)
    } else if slice_contains_any(compat, &[b"xhci", b"dwc3"]) {
        (DeviceClass::UsbXhci, 0x0C, 0x03, 0x30)
    } else if slice_contains_any(compat, &[b"usb-ehci", b"usb-ohci", b"ehci", b"ohci"]) {
        (DeviceClass::UsbXhci, 0x0C, 0x03, 0x20)
    } else if slice_contains_any(
        compat,
        &[b"touchscreen", b"goodix", b"edt-ft5", b"atmel,maxtouch", b"ft5x", b"synaptics,dsx"],
    ) {
        (DeviceClass::UsbHid, 0x09, 0x05, 0x00)
    } else if slice_contains_any(compat, &[b"hid-over-i2c", b"i2c-hid-of", b"elan", b"synaptics"]) {
        (DeviceClass::UsbHid, 0x09, 0x04, 0x01)
    } else if slice_contains_any(compat, &[b"i8042", b"virtio-input", b"virtio,input", b"gpio-keys", b"keypad"]) {
        (DeviceClass::UsbHid, 0x09, 0x00, 0x00)
    } else if slice_contains_any(compat, &[b"nvme"]) {
        (DeviceClass::StorageNvme, 0x01, 0x08, 0x02)
    } else if slice_contains_any(compat, &[b"ahci", b"sata"]) {
        (DeviceClass::StorageAhci, 0x01, 0x06, 0x01)
    } else if slice_contains_any(
        compat,
        &[b"brcm,bcm43", b"qcom,wcn", b"ath10k", b"ath11k", b"mt76", b"iwlwifi", b"rtl8", b"sdio", b"wlan", b"wifi"],
    ) {
        (DeviceClass::NetworkWifi, 0x02, 0x80, 0x00)
    } else if slice_contains_any(compat, &[b"ufshc", b"ufs", b"sdhci", b"mmc-pwrseq", b"sdmmc", b"emmc", b"mmc"]) {
        (DeviceClass::StorageUfs, 0x01, 0x09, 0x01)
    } else if slice_contains_any(compat, &[b"virtio,mmio", b"ethernet", b"macb", b"gmac", b"emac", b"fec", b"stmmac"]) {
        (DeviceClass::NetworkEth, 0x02, 0x00, 0x00)
    } else if slice_contains_any(
        compat,
        &[b"simple-framebuffer", b"drm", b"gpu", b"display", b"dsi", b"hdmi", b"mdp", b"dpu", b"mali", b"adreno", b"vc4"],
    ) {
        (DeviceClass::DisplayGpu, 0x03, 0x00, 0x00)
    } else if slice_contains_any(compat, &[b"snps,designware-i2c", b"i2c"]) {
        (DeviceClass::I2cBus, 0x0C, 0x80, 0x00)
    } else if slice_contains_any(compat, &[b"hda", b"audio", b"i2s", b"sound", b"alsa", b"es83", b"wm89", b"rt56"]) {
        (DeviceClass::Audio, 0x04, 0x03, 0x00)
    } else {
        (DeviceClass::Unknown, 0xFF, 0x00, 0x00)
    }
}

fn classify_compat_slice(compat: &[u8]) -> DeviceClass {
    classify_compat_triplet(compat).0
}

pub fn is_valid_probe_phys_addr(addr: u64, size: u64, handoff: &BootHandoff, allow_ram: bool) -> bool {
    if addr < 0x1000 || size == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(size) else {
        return false;
    };
    if end > (1u64 << 52) {
        return false;
    }
    let fb = handoff.fb;
    if fb.phys_addr != 0 && fb.size_bytes != 0 {
        let fb_end = fb.phys_addr.saturating_add(fb.size_bytes);
        if addr >= fb.phys_addr && end <= fb_end {
            return true;
        }
    }
    let cnt = handoff.region_count.min(handoff.regions.len());
    let mut i = 0usize;
    while i < cnt {
        let r = handoff.regions[i];
        if r.length != 0 {
            let rend = r.base.saturating_add(r.length);
            let overlaps = addr < rend && end > r.base;
            if overlaps {
                if !allow_ram && r.kind == 1 {
                    return false;
                }
                if allow_ram && r.kind == 2 {
                    return false;
                }
            }
        }
        i += 1;
    }
    true
}

#[inline]
unsafe fn mmio_read_u32(addr: u64) -> u32 {
    crate::trap::probe_mmio_u32(addr)
}

#[inline]
unsafe fn mmio_write_u32(addr: u64, val: u32) {
    let _ = crate::trap::safe_mmio_write_u32(addr, val);
}

fn register_segment(handoff: &mut BootHandoff, prof: &mut SavedHardwareProfile, seg: PciSegmentDesc) {
    if seg.ecam_base == 0 || seg.start_bus > seg.end_bus {
        return;
    }
    let mut i = 0usize;
    while i < prof.segment_count as usize && i < MAX_PCIE_SEGMENTS {
        if prof.segments[i].ecam_base == seg.ecam_base
            && prof.segments[i].segment_group == seg.segment_group
        {
            return;
        }
        i += 1;
    }
    let cnt = prof.segment_count as usize;
    if cnt < MAX_PCIE_SEGMENTS {
        prof.segments[cnt] = seg;
        prof.segment_count = (cnt + 1) as u8;
    }
    let hcnt = handoff.segment_count as usize;
    if hcnt < MAX_PCIE_SEGMENTS {
        handoff.segments[hcnt] = seg;
        handoff.segment_count = (hcnt + 1) as u8;
    }
    if prof.ecam_base == 0 {
        prof.ecam_base = seg.ecam_base;
    }
}

fn record_acpi_table(handoff: &mut BootHandoff, tbl_phys: u64, th: &AcpiSdtHeader, csum_ok: bool) {
    let cnt = handoff.acpi_table_count as usize;
    if cnt >= MAX_ACPI_TABLES {
        return;
    }
    let mut k = 0usize;
    while k < cnt {
        if handoff.acpi_tables[k].phys_addr == tbl_phys {
            return;
        }
        k += 1;
    }
    handoff.acpi_tables[cnt] = AcpiTableSummary {
        signature: th.signature,
        revision: th.revision,
        checksum_ok: csum_ok as u8,
        _pad: [0; 2],
        length: th.length,
        oem_revision: th.oem_revision,
        phys_addr: tbl_phys,
        oem_id: th.oem_id,
        _pad2: [0; 2],
    };
    handoff.acpi_table_count = (cnt + 1) as u32;
}

fn copy_trunc(dst: &mut [u8], src: &[u8]) -> usize {
    let n = src.len().min(dst.len());
    let mut i = 0usize;
    while i < n {
        dst[i] = src[i];
        i += 1;
    }
    n
}

fn has_device_identifier(handoff: &BootHandoff, bus_type: BusType, ident: &[u8]) -> bool {
    let n = (handoff.device_count as usize).min(MAX_UNIVERSAL_DEVICES);
    let mut i = 0usize;
    while i < n {
        let d = &handoff.devices[i];
        if d.bus_type == bus_type {
            let cmp_len = ident.len().min(64);
            if d.raw_identifier[..cmp_len] == ident[..cmp_len]
                && (cmp_len == 64 || d.raw_identifier[cmp_len] == 0)
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn decode_eisa_id(compressed_le: u32, out: &mut [u8; 64]) -> usize {
    // EISA 32-bit compressed ID is stored big-endian logically inside little-endian AML DWord
    let id = compressed_le.swap_bytes();
    let c0 = b'@' + (((id >> 26) & 0x1F) as u8);
    let c1 = b'@' + (((id >> 21) & 0x1F) as u8);
    let c2 = b'@' + (((id >> 16) & 0x1F) as u8);
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    out[0] = if (b'A'..=b'Z').contains(&c0) { c0 } else { b'?' };
    out[1] = if (b'A'..=b'Z').contains(&c1) { c1 } else { b'?' };
    out[2] = if (b'A'..=b'Z').contains(&c2) { c2 } else { b'?' };
    out[3] = HEX[((id >> 12) & 0xF) as usize];
    out[4] = HEX[((id >> 8) & 0xF) as usize];
    out[5] = HEX[((id >> 4) & 0xF) as usize];
    out[6] = HEX[(id & 0xF) as usize];
    7
}

fn classify_acpi_hid_triplet(hid: &[u8]) -> (DeviceClass, u8, u8, u8) {
    // Serial UART (16550 compatible) — NOT I2C!
    if hid.starts_with(b"PNP05") {
        (DeviceClass::Unknown, 0x07, 0x00, 0x02)
    // PS/2 Keyboard & Mouse
    } else if hid.starts_with(b"PNP0303") || hid.starts_with(b"PNP03") {
        (DeviceClass::UsbHid, 0x09, 0x00, 0x00)
    } else if hid.starts_with(b"PNP0F03")
        || hid.starts_with(b"PNP0F13")
        || hid.starts_with(b"PNP0F12")
        || hid.starts_with(b"PNP0F")
    {
        (DeviceClass::UsbHid, 0x09, 0x02, 0x00)
    // DesignWare I2C host controllers
    } else if hid.starts_with(b"INT33C2")
        || hid.starts_with(b"INT33C3")
        || hid.starts_with(b"INT3446")
        || hid.starts_with(b"INT3447")
        || hid.starts_with(b"AMDI0010")
    {
        (DeviceClass::I2cBus, 0x0C, 0x80, 0x00)
    // HID-over-I2C touchpads / touchscreens
    } else if hid.starts_with(b"PNP0C50")
        || hid.starts_with(b"SYNA")
        || hid.starts_with(b"ELAN")
        || hid.starts_with(b"MSFT0001")
        || hid.starts_with(b"GXTP")
    {
        (DeviceClass::UsbHid, 0x09, 0x04, 0x01)
    } else if hid.starts_with(b"PNP0A0") {
        (DeviceClass::PcieBridge, 0x06, 0x00, 0x00)
    } else if hid.starts_with(b"PNP010") || hid.starts_with(b"ACPI000E") {
        (DeviceClass::Timer, 0x08, 0x02, 0x00)
    } else if hid.starts_with(b"PNP000") || hid.starts_with(b"ACPI0007") {
        (DeviceClass::InterruptCtrl, 0x08, 0x00, 0x00)
    } else if hid.starts_with(b"PNP0D1") || hid.starts_with(b"QEMU0002") {
        (DeviceClass::UsbXhci, 0x0C, 0x03, 0x30)
    } else {
        (DeviceClass::Unknown, 0xFF, 0x00, 0x00)
    }
}

fn classify_acpi_hid(hid: &[u8]) -> DeviceClass {
    classify_acpi_hid_triplet(hid).0
}

/// Scans DSDT/SSDT AML bytecode (zero-heap, read-only) for `_HID`/`_CID` device identifiers
/// and nearby CRS resource templates (`Memory32Fixed` 0x86, `IOPort` 0x47,
/// `I2cSerialBusV2`/`GenericSerialBus` 0x8E, and `Interrupt`/`IRQ` 0x89/0x22/0x23).
fn scan_aml_for_hid_devices(aml_ptr: *const u8, aml_len: usize, handoff: &mut BootHandoff) {
    let aml_len = aml_len.min(512 * 1024);
    if aml_ptr.is_null() || aml_len < 40 {
        return;
    }
    let mut i = 36usize; // skip AcpiSdtHeader
    let mut outer_steps = 0usize;
    while i + 10 <= aml_len && outer_steps < 524_288 {
        outer_steps += 1;
        let prev_i = i;
        if (handoff.device_count as usize) >= MAX_UNIVERSAL_DEVICES {
            break;
        }
        // SAFETY: Bounds checked against `aml_len`.
        let op = unsafe { *aml_ptr.add(i) };
        let b1 = unsafe { *aml_ptr.add(i + 1) };
        let b2 = unsafe { *aml_ptr.add(i + 2) };
        let b3 = unsafe { *aml_ptr.add(i + 3) };
        let b4 = unsafe { *aml_ptr.add(i + 4) };
        let is_hid = op == 0x08
            && b1 == 0x5F
            && (b2 == 0x48 || b2 == 0x43)
            && b3 == 0x49
            && b4 == 0x44;
        if !is_hid {
            i = prev_i.saturating_add(1);
            continue;
        }

        let val_tag = unsafe { *aml_ptr.add(i + 5) };
        let mut ident = [0u8; 64];
        let mut ilen = 0usize;
        if val_tag == 0x0D {
            let mut k = 0usize;
            while i + 6 + k < aml_len && k < 63 {
                let ch = unsafe { *aml_ptr.add(i + 6 + k) };
                if ch == 0 {
                    break;
                }
                if (0x20..=0x7E).contains(&ch) {
                    ident[ilen] = ch;
                    ilen += 1;
                }
                k += 1;
            }
        } else if val_tag == 0x0C && i + 10 <= aml_len {
            let raw_eisa = unsafe { read_unaligned(aml_ptr.add(i + 6).cast::<u32>()) };
            ilen = decode_eisa_id(raw_eisa, &mut ident);
        }

        if ilen >= 4 && !has_device_identifier(handoff, BusType::AcpiDevice, &ident[..ilen]) {
            let (cls, cc, sc, pif) = classify_acpi_hid_triplet(&ident[..ilen]);
            let mut bars = [DeviceResource::empty(); MAX_MMIO_BARS];
            let mut bcnt = 0u8;
            let mut irq_line = 0u32;
            let mut i2c_slave_addr = 0u16;
            let mut is_hid_i2c = false;
            let mut has_ps0 = false;
            let mut ps0_gate_mmio = 0u64;
            let win_end = i.saturating_add(320).min(aml_len);
            let mut j = i.saturating_add(8);
            let mut inner_steps = 0usize;
            while j + 3 <= win_end && inner_steps < 320 {
                inner_steps += 1;
                let prev_j = j;
                let tag = unsafe { *aml_ptr.add(j) };
                if j + 4 <= win_end
                    && unsafe { *aml_ptr.add(j) } == 0x5F
                    && unsafe { *aml_ptr.add(j + 1) } == 0x50
                    && unsafe { *aml_ptr.add(j + 2) } == 0x53
                    && unsafe { *aml_ptr.add(j + 3) } == 0x30
                {
                    // AML `_PS0` method / object discovered in device scope
                    has_ps0 = true;
                    j += 4;
                    continue;
                } else if tag == 0x5B && j + 2 <= win_end && unsafe { *aml_ptr.add(j + 1) } == 0x84 {
                    // AML `PowerResource` Op (`0x5B 0x84`)
                    has_ps0 = true;
                    j += 2;
                    continue;
                } else if tag == 0x86 && j + 12 <= win_end && (bcnt as usize) < MAX_MMIO_BARS {
                    // Large Memory32Fixed descriptor
                    let dlen = unsafe { read_unaligned(aml_ptr.add(j + 1).cast::<u16>()) };
                    if dlen == 9 {
                        let base = unsafe { read_unaligned(aml_ptr.add(j + 4).cast::<u32>()) } as u64;
                        let sz = unsafe { read_unaligned(aml_ptr.add(j + 8).cast::<u32>()) } as u64;
                        if base != 0 && sz != 0 {
                            if ps0_gate_mmio == 0 {
                                ps0_gate_mmio = base;
                            }
                            bars[bcnt as usize] = DeviceResource {
                                phys_addr: base,
                                size: sz,
                                flags: ResFlags::MMIO | ResFlags::ACTIVE,
                                active: 1,
                                is_io: 0,
                                is_64bit: 0,
                                is_prefetchable: 0,
                            };
                            bcnt += 1;
                            j += 12;
                            continue;
                        }
                    }
                } else if tag == 0x47 && j + 8 <= win_end && (bcnt as usize) < MAX_MMIO_BARS {
                    // Small IO Port descriptor
                    let min_port = unsafe { read_unaligned(aml_ptr.add(j + 2).cast::<u16>()) } as u64;
                    let plen = unsafe { *aml_ptr.add(j + 7) } as u64;
                    if min_port != 0 && plen != 0 {
                        bars[bcnt as usize] = DeviceResource {
                            phys_addr: min_port,
                            size: plen,
                            flags: ResFlags::IO_PORT | ResFlags::ACTIVE,
                            active: 1,
                            is_io: 1,
                            is_64bit: 0,
                            is_prefetchable: 0,
                        };
                        bcnt += 1;
                        j += 8;
                        continue;
                    }
                } else if tag == 0x8E && j + 18 <= win_end {
                    // Large GenericSerialBus / I2cSerialBusV2 descriptor (ACPI Table 6-226/6-228)
                    let dlen = unsafe { read_unaligned(aml_ptr.add(j + 1).cast::<u16>()) } as usize;
                    let bus_type = unsafe { *aml_ptr.add(j + 5) };
                    let type_flags = unsafe { read_unaligned(aml_ptr.add(j + 7).cast::<u16>()) };
                    let type_data_len = unsafe { read_unaligned(aml_ptr.add(j + 10).cast::<u16>()) } as usize;
                    if bus_type == 0x01 && dlen >= 15 && type_data_len >= 6 && j + 18 <= win_end {
                        let raw_addr = unsafe { read_unaligned(aml_ptr.add(j + 16).cast::<u16>()) };
                        let addr = if (type_flags & 0x01) != 0 {
                            raw_addr & 0x03FF
                        } else {
                            raw_addr & 0x007F
                        };
                        if addr != 0 {
                            i2c_slave_addr = addr;
                            is_hid_i2c = true;
                        }
                        let step = dlen.saturating_add(3);
                        if j + step <= win_end {
                            j += step;
                            continue;
                        }
                    }
                } else if tag == 0x89 && j + 9 <= win_end {
                    // Large Extended Interrupt descriptor: tag(1), len(2), flags(1), count(1), gsi[0](4)
                    let dlen = unsafe { read_unaligned(aml_ptr.add(j + 1).cast::<u16>()) } as usize;
                    let icnt = unsafe { *aml_ptr.add(j + 4) };
                    if dlen >= 6 && icnt >= 1 {
                        let gsi = unsafe { read_unaligned(aml_ptr.add(j + 5).cast::<u32>()) };
                        if gsi != 0 && irq_line == 0 {
                            irq_line = gsi;
                        }
                        let step = dlen.saturating_add(3);
                        if j + step <= win_end {
                            j += step;
                            continue;
                        }
                    }
                } else if (tag == 0x22 || tag == 0x23) && j + 3 <= win_end {
                    // Small IRQ descriptor (2 or 3 bytes payload)
                    let mask = unsafe { read_unaligned(aml_ptr.add(j + 1).cast::<u16>()) };
                    if mask != 0 && irq_line == 0 {
                        irq_line = mask.trailing_zeros();
                    }
                    j += if tag == 0x23 { 4 } else { 3 };
                    continue;
                }
                j = if j > prev_j { j } else { prev_j.saturating_add(1) };
            }

            if has_ps0 && ps0_gate_mmio >= 0x1000 && is_valid_probe_phys_addr(ps0_gate_mmio, 4, handoff, false) {
                record_norm_hw_op(NormHwKind::AcpiPowerGate, cc, ps0_gate_mmio, 4);
            }

            // Zero-filter rule: insert both known and unknown ACPI devices
            if let Some(udev) = alloc_universal_device(handoff) {
                udev.bus_type = BusType::AcpiDevice;
                udev.category = if cls == DeviceClass::Unknown && cc == 0xFF {
                    DeviceCategory::UnknownOrCustom
                } else {
                    DeviceCategory::KnownClass(cls)
                };
                udev.class_code = cc;
                udev.subclass = if is_hid_i2c && cc == 0x09 { 0x04 } else { sc };
                udev.prog_if = if is_hid_i2c && cc == 0x09 { 0x01 } else { pif };
                udev.present = 1;
                udev.irq_line = irq_line;
                udev.subsystem_id = i2c_slave_addr;
                udev.bar_count = bcnt;
                udev.raw_identifier = ident;
                udev.bars = bars;
            }
        }
        i = prev_i.saturating_add(6);
    }
}

const MAX_DISCOVERED_CPUS: usize = 32;
struct SyncCpuIds(core::cell::UnsafeCell<[u64; MAX_DISCOVERED_CPUS]>);
// SAFETY: Populated sequentially during boot discovery before SMP startup.
unsafe impl Sync for SyncCpuIds {}

static DISCOVERED_CPU_IDS: SyncCpuIds = SyncCpuIds(core::cell::UnsafeCell::new([0u64; MAX_DISCOVERED_CPUS]));
static DISCOVERED_CPU_COUNT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
// 0 = unknown, 1 = smc, 2 = hvc
static PSCI_CONDUIT_MODE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

fn record_cpu_hw_id(hw_id: u64) {
    let n = DISCOVERED_CPU_COUNT.load(core::sync::atomic::Ordering::Acquire);
    if n >= MAX_DISCOVERED_CPUS {
        return;
    }
    // SAFETY: Single-core firmware discovery phase.
    let arr = unsafe { &mut *DISCOVERED_CPU_IDS.0.get() };
    let mut i = 0usize;
    while i < n {
        if arr[i] == hw_id {
            return;
        }
        i += 1;
    }
    arr[n] = hw_id;
    DISCOVERED_CPU_COUNT.store(n + 1, core::sync::atomic::Ordering::Release);
}

pub fn discovered_cpu_hw_ids() -> &'static [u64] {
    let n = DISCOVERED_CPU_COUNT
        .load(core::sync::atomic::Ordering::Acquire)
        .min(MAX_DISCOVERED_CPUS);
    // SAFETY: Read-only slice of entries populated during boot discovery.
    unsafe { core::slice::from_raw_parts((*DISCOVERED_CPU_IDS.0.get()).as_ptr(), n) }
}

#[allow(dead_code)]
pub fn psci_uses_hvc() -> Option<bool> {
    match PSCI_CONDUIT_MODE.load(core::sync::atomic::Ordering::Acquire) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

fn parse_madt_subtables(tbl_ptr: *const u8, tlen: usize, hdr_size: usize, prof: &mut SavedHardwareProfile) {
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
                let apic_id = unsafe { *tbl_ptr.add(off + 3) } as u64;
                let flags = unsafe { read_unaligned(tbl_ptr.add(off + 4).cast::<u32>()) };
                if (flags & 0x3) != 0 {
                    record_cpu_hw_id(apic_id);
                    cpu_cnt = cpu_cnt.saturating_add(1);
                }
            }
            9 if rlen >= 16 => {
                let x2apic_id = unsafe { read_unaligned(tbl_ptr.add(off + 4).cast::<u32>()) } as u64;
                let flags = unsafe { read_unaligned(tbl_ptr.add(off + 8).cast::<u32>()) };
                if (flags & 0x3) != 0 {
                    record_cpu_hw_id(x2apic_id);
                    cpu_cnt = cpu_cnt.saturating_add(1);
                }
            }
            11 if rlen >= 80 => {
                let flags = unsafe { read_unaligned(tbl_ptr.add(off + 12).cast::<u32>()) };
                let mpidr = unsafe { read_unaligned(tbl_ptr.add(off + 68).cast::<u64>()) };
                if (flags & 0x1) != 0 {
                    record_cpu_hw_id(mpidr);
                    cpu_cnt = cpu_cnt.saturating_add(1);
                }
            }
            12 if rlen >= 24 && prof.intc_base == 0 => {
                prof.intc_base = unsafe { read_unaligned(tbl_ptr.add(off + 8).cast::<u64>()) };
            }
            24 if rlen >= 36 => {
                let flags = unsafe { read_unaligned(tbl_ptr.add(off + 4).cast::<u32>()) };
                let hart_id = unsafe { read_unaligned(tbl_ptr.add(off + 12).cast::<u64>()) };
                if (flags & 0x1) != 0 {
                    record_cpu_hw_id(hart_id);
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
    if !is_valid_probe_phys_addr(rsdp_phys, 36, handoff, true) {
        return;
    }
    if crate::trap::safe_mmio_read_u32(rsdp_phys).is_none() {
        return;
    }
    let rsdp_ptr = rsdp_phys as *const u8;
    // SAFETY: `rsdp_phys` validated against boot memory map and trap-probed.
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
    let hdr_size = core::mem::size_of::<AcpiSdtHeader>();
    if !is_valid_probe_phys_addr(root_phys, hdr_size as u64, handoff, true) {
        return;
    }
    if crate::trap::safe_mmio_read_u32(root_phys).is_none() {
        return;
    }

    let root_hdr: AcpiSdtHeader = unsafe { read_unaligned((root_phys as *const u8).cast::<AcpiSdtHeader>()) };
    let root_len = root_hdr.length as usize;
    if root_len < hdr_size
        || root_len > 64 * 1024
        || !is_valid_probe_phys_addr(root_phys, root_len as u64, handoff, true)
        || !acpi_checksum_ok(root_phys as *const u8, root_len)
    {
        return;
    }
    record_acpi_table(handoff, root_phys, &root_hdr, true);

    let entry_size = if use_xsdt { 8usize } else { 4usize };
    let count = ((root_len - hdr_size) / entry_size).min(256);

    let mut i = 0usize;
    while i < count {
        let Some(ent_off) = hdr_size.checked_add(i.saturating_mul(entry_size)) else {
            break;
        };
        let Some(ent_addr) = root_phys.checked_add(ent_off as u64) else {
            break;
        };
        let tbl_phys = if use_xsdt {
            unsafe { read_unaligned(ent_addr as *const u64) }
        } else {
            unsafe { read_unaligned(ent_addr as *const u32) as u64 }
        };
        if !is_valid_probe_phys_addr(tbl_phys, hdr_size as u64, handoff, true)
            || crate::trap::safe_mmio_read_u32(tbl_phys).is_none()
        {
            i += 1;
            continue;
        }
        let tbl_ptr = tbl_phys as *const u8;
        let th: AcpiSdtHeader = unsafe { read_unaligned(tbl_ptr.cast::<AcpiSdtHeader>()) };
        let tlen = th.length as usize;
        let valid_tbl = tlen >= hdr_size
            && tlen <= 512 * 1024
            && is_valid_probe_phys_addr(tbl_phys, tlen as u64, handoff, true);
        let csum_ok = valid_tbl && acpi_checksum_ok(tbl_ptr, tlen);
        if valid_tbl {
            record_acpi_table(handoff, tbl_phys, &th, csum_ok);
        }
        if !csum_ok {
            i += 1;
            continue;
        }

        if &th.signature == b"MCFG" && tlen >= hdr_size + 8 + core::mem::size_of::<McfgAlloc>() {
            let entry_sz = core::mem::size_of::<McfgAlloc>();
            let n_entries = (tlen - (hdr_size + 8)) / entry_sz;
            let mut s = 0usize;
            while s < n_entries && s < MAX_PCIE_SEGMENTS {
                // SAFETY: Offset and bounds checked against validated `tlen`.
                let ent: McfgAlloc = unsafe {
                    read_unaligned(tbl_ptr.add(hdr_size + 8 + s * entry_sz).cast::<McfgAlloc>())
                };
                if ent.base_address != 0 {
                    register_segment(
                        handoff,
                        prof,
                        PciSegmentDesc {
                            ecam_base: ent.base_address,
                            segment_group: ent.pci_segment_group,
                            start_bus: ent.start_bus,
                            end_bus: ent.end_bus,
                            active: 1,
                            _pad: [0; 3],
                        },
                    );
                }
                s += 1;
            }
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
        } else if &th.signature == b"FACP" && tlen >= 48 {
            // FADT: extract DSDT (prefer 64-bit X_Dsdt at offset 140 when valid)
            let dsdt32 = unsafe { read_unaligned(tbl_ptr.add(40).cast::<u32>()) } as u64;
            let dsdt64 = if tlen >= 148 {
                unsafe { read_unaligned(tbl_ptr.add(140).cast::<u64>()) }
            } else {
                0
            };
            let dsdt_phys = if dsdt64 != 0 { dsdt64 } else { dsdt32 };
            if is_valid_probe_phys_addr(dsdt_phys, hdr_size as u64, handoff, true)
                && crate::trap::safe_mmio_read_u32(dsdt_phys).is_some()
            {
                let dptr = dsdt_phys as *const u8;
                let dh: AcpiSdtHeader = unsafe { read_unaligned(dptr.cast::<AcpiSdtHeader>()) };
                let dlen = dh.length as usize;
                let d_valid = dlen >= hdr_size
                    && dlen <= 512 * 1024
                    && is_valid_probe_phys_addr(dsdt_phys, dlen as u64, handoff, true);
                let d_ok = d_valid && acpi_checksum_ok(dptr, dlen);
                if d_valid {
                    record_acpi_table(handoff, dsdt_phys, &dh, d_ok);
                    if d_ok {
                        scan_aml_for_hid_devices(dptr, dlen, handoff);
                    }
                }
            }
        } else if &th.signature == b"SSDT" {
            scan_aml_for_hid_devices(tbl_ptr, tlen, handoff);
        }
        i += 1;
    }
}

// ---------------------------------------------------------------------------
// Unfiltered Pure `#![no_std]` Flattened Devicetree (FDT / DTB) Scanner
// ---------------------------------------------------------------------------

const FDT_MAGIC: u32 = 0xD00D_FEED;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;
const FDT_END: u32 = 9;

#[derive(Clone, Copy)]
struct DtbNodeScope {
    path_start: usize,
    path_len: usize,
    name: [u8; 64],
    name_len: usize,
    compat: [u8; 64],
    compat_len: usize,
    addr_cells: u32,
    size_cells: u32,
    child_addr_cells: u32,
    child_size_cells: u32,
    is_cpu: bool,
    is_memory: bool,
    is_reserved_mem: bool,
    is_pcie: bool,
    is_intc: bool,
    is_timer: bool,
    is_serial: bool,
    is_chosen: bool,
    is_aliases: bool,
    reg_count: u8,
    regs: [DeviceResource; MAX_MMIO_BARS],
    irq_line: u32,
    bus_start: u8,
    bus_end: u8,
    is_i2c_child: bool,
    is_psci: bool,
    is_simple_fb: bool,
    fb_width: u32,
    fb_height: u32,
    fb_stride_bytes: u32,
    fb_format: u8,
    cpu_hw_id: u64,
    has_cpu_hw_id: bool,
    i2c_slave_addr: u16,
    hid_descr_addr: u16,
    phandle: u32,
    clk_phandle: u32,
    rst_phandle: u32,
    pd_phandle: u32,
    pinctrl_phandle: u32,
}

impl DtbNodeScope {
    const fn empty() -> Self {
        Self {
            path_start: 0,
            path_len: 0,
            name: [0; 64],
            name_len: 0,
            compat: [0; 64],
            compat_len: 0,
            addr_cells: 2,
            size_cells: 2,
            child_addr_cells: 2,
            child_size_cells: 2,
            is_cpu: false,
            is_memory: false,
            is_reserved_mem: false,
            is_pcie: false,
            is_intc: false,
            is_timer: false,
            is_serial: false,
            is_chosen: false,
            is_aliases: false,
            reg_count: 0,
            regs: [DeviceResource::empty(); MAX_MMIO_BARS],
            irq_line: 0,
            bus_start: 0,
            bus_end: 255,
            is_i2c_child: false,
            is_psci: false,
            is_simple_fb: false,
            fb_width: 0,
            fb_height: 0,
            fb_stride_bytes: 0,
            fb_format: 1,
            cpu_hw_id: 0,
            has_cpu_hw_id: false,
            i2c_slave_addr: 0,
            hid_descr_addr: 0,
            phandle: 0,
            clk_phandle: 0,
            rst_phandle: 0,
            pd_phandle: 0,
            pinctrl_phandle: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct DtbAlias {
    key: [u8; 16],
    key_len: usize,
    path: [u8; 64],
    path_len: usize,
}

impl DtbAlias {
    const fn empty() -> Self {
        Self {
            key: [0; 16],
            key_len: 0,
            path: [0; 64],
            path_len: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct DtbSerialCand {
    path: [u8; 64],
    path_len: usize,
    base: u64,
}

impl DtbSerialCand {
    const fn empty() -> Self {
        Self {
            path: [0; 64],
            path_len: 0,
            base: 0,
        }
    }
}

fn cstr_eq_bounded(ptr: *const u8, max_len: usize, target: &[u8]) -> bool {
    if target.len() >= max_len {
        return false;
    }
    let mut i = 0usize;
    while i < target.len() {
        // SAFETY: Bounded inside validated FDT strings block.
        if unsafe { *ptr.add(i) } != target[i] {
            return false;
        }
        i += 1;
    }
    // SAFETY: Bounded by `max_len`.
    unsafe { *ptr.add(target.len()) == 0 }
}

fn cstr_slice_bounded<'a>(ptr: *const u8, max_len: usize) -> &'a [u8] {
    let mut n = 0usize;
    while n < max_len && n < 64 {
        // SAFETY: Bounded by `max_len`.
        if unsafe { *ptr.add(n) } == 0 {
            break;
        }
        n += 1;
    }
    // SAFETY: Valid slice inside FDT strings block.
    unsafe { core::slice::from_raw_parts(ptr, n) }
}

fn slice_contains_any(haystack: &[u8], needles: &[&[u8]]) -> bool {
    for &needle in needles {
        if needle.is_empty() || needle.len() > haystack.len() {
            continue;
        }
        let mut i = 0usize;
        while i + needle.len() <= haystack.len() {
            if &haystack[i..i + needle.len()] == needle {
                return true;
            }
            i += 1;
        }
    }
    false
}

fn read_be_cells(ptr: *const u8, off: usize, cells: u32) -> u64 {
    if cells == 0 {
        return 0;
    }
    if cells == 1 {
        // SAFETY: Caller verified property buffer length covers 4 bytes.
        return u32::from_be(unsafe { read_unaligned(ptr.add(off).cast::<u32>()) }) as u64;
    }
    let mut val = 0u64;
    let start_cell = cells.saturating_sub(2);
    let mut c = start_cell;
    while c < cells {
        // SAFETY: Caller verified property buffer length covers `cells * 4` bytes.
        let word = u32::from_be(unsafe { read_unaligned(ptr.add(off + (c as usize) * 4).cast::<u32>()) });
        val = (val << 32) | (word as u64);
        c += 1;
    }
    val
}

fn copy_compatible_list(dst: &mut [u8; 64], raw: &[u8]) -> usize {
    let mut out = 0usize;
    let mut i = 0usize;
    while i < raw.len() && out < 64 {
        let b = raw[i];
        if b == 0 {
            if out > 0 && i + 1 < raw.len() && raw[i + 1] != 0 && out + 1 < 64 {
                dst[out] = b',';
                out += 1;
            }
        } else {
            dst[out] = b;
            out += 1;
        }
        i += 1;
    }
    out
}

fn parse_dtb_full(dtb_phys: u64, handoff: &mut BootHandoff, prof: &mut SavedHardwareProfile) {
    DTB_INITRD_START.store(0, Ordering::Release);
    DTB_INITRD_END.store(0, Ordering::Release);
    if !is_valid_probe_phys_addr(dtb_phys, 40, handoff, true) {
        return;
    }
    if crate::trap::safe_mmio_read_u32(dtb_phys).is_none() {
        return;
    }
    let base_ptr = dtb_phys as *const u8;
    // SAFETY: `dtb_phys` validated against boot memory map and trap-probed.
    let magic = u32::from_be(unsafe { read_unaligned(base_ptr.cast::<u32>()) });
    if magic != FDT_MAGIC {
        return;
    }
    let totalsize = u32::from_be(unsafe { read_unaligned(base_ptr.add(4).cast::<u32>()) }) as usize;
    let off_struct = u32::from_be(unsafe { read_unaligned(base_ptr.add(8).cast::<u32>()) }) as usize;
    let off_strings = u32::from_be(unsafe { read_unaligned(base_ptr.add(12).cast::<u32>()) }) as usize;
    let size_strings = u32::from_be(unsafe { read_unaligned(base_ptr.add(32).cast::<u32>()) }) as usize;
    let size_struct = u32::from_be(unsafe { read_unaligned(base_ptr.add(36).cast::<u32>()) }) as usize;

    if totalsize < 40
        || totalsize > 4 * 1024 * 1024
        || off_struct >= totalsize
        || off_strings >= totalsize
        || !is_valid_probe_phys_addr(dtb_phys, totalsize as u64, handoff, true)
    {
        return;
    }
    let struct_end = off_struct.saturating_add(size_struct).min(totalsize);
    let strings_end = off_strings.saturating_add(size_strings).min(totalsize);

    // SAFETY: Single-core UEFI bootstrap loader executes parse_dtb_full sequentially.
    let work = unsafe { &mut *DTB_WORK.0.get() };
    unsafe { write_bytes((work as *mut DtbWorkArea).cast::<u8>(), 0, core::mem::size_of::<DtbWorkArea>()) };
    let scopes = &mut work.scopes;
    let aliases = &mut work.aliases;
    let serials = &mut work.serials;
    let phandles = &mut work.phandles;
    let deps = &mut work.deps;
    let mut depth: usize = 0;
    let mut path_buf = [0u8; 128];
    let mut path_used: usize = 0;

    let mut alias_cnt: usize = 0;
    let mut serial_cnt: usize = 0;
    let mut phandle_cnt: usize = 0;
    let mut dep_cnt: usize = 0;
    let mut chosen_stdout = [0u8; 64];
    let mut chosen_stdout_len: usize = 0;
    let mut cpu_cnt: u16 = 0;

    let mut cur = off_struct;
    let mut tok_steps = 0usize;
    while cur + 4 <= struct_end && tok_steps < 131_072 {
        tok_steps += 1;
        let tok = u32::from_be(unsafe { read_unaligned(base_ptr.add(cur).cast::<u32>()) });
        cur += 4;
        match tok {
            FDT_BEGIN_NODE => {
                let name_start = cur;
                while cur < struct_end && unsafe { *base_ptr.add(cur) } != 0 {
                    cur += 1;
                }
                let name_len = cur - name_start;
                // SAFETY: Bounded inside `struct_end`.
                let name_slice = unsafe { core::slice::from_raw_parts(base_ptr.add(name_start), name_len) };
                cur = ((cur + 1) + 3) & !3;

                let (parent_addr, parent_size, parent_resmem) = if depth > 0 {
                    (
                        scopes[depth - 1].child_addr_cells,
                        scopes[depth - 1].child_size_cells,
                        scopes[depth - 1].is_reserved_mem,
                    )
                } else {
                    (2, 2, false)
                };

                let prev_path_used = path_used;
                if name_slice.is_empty() {
                    path_buf[0] = b'/';
                    path_used = 1;
                } else {
                    if path_used > 1 && path_used < path_buf.len() {
                        path_buf[path_used] = b'/';
                        path_used += 1;
                    } else if path_used == 0 {
                        path_buf[0] = b'/';
                        path_used = 1;
                    }
                    let copy_n = name_slice.len().min(path_buf.len().saturating_sub(path_used));
                    let mut k = 0usize;
                    while k < copy_n {
                        path_buf[path_used + k] = name_slice[k];
                        k += 1;
                    }
                    path_used += copy_n;
                }

                if depth < scopes.len() {
                    let parent_is_i2c = depth > 0
                        && slice_contains_any(
                            &scopes[depth - 1].compat[..scopes[depth - 1].compat_len],
                            &[b"i2c"],
                        );
                    let sc = &mut scopes[depth];
                    unsafe { write_bytes((sc as *mut DtbNodeScope).cast::<u8>(), 0, core::mem::size_of::<DtbNodeScope>()) };
                    sc.path_start = prev_path_used;
                    sc.path_len = path_used;
                    sc.name_len = copy_trunc(&mut sc.name, name_slice);
                    sc.addr_cells = parent_addr;
                    sc.size_cells = parent_size;
                    sc.child_addr_cells = 2;
                    sc.child_size_cells = 1;
                    sc.bus_end = 255;
                    sc.fb_format = 1;
                    sc.is_cpu = name_slice == b"cpus" || name_slice.starts_with(b"cpu@");
                    sc.is_memory = name_slice == b"memory" || name_slice.starts_with(b"memory@");
                    sc.is_reserved_mem = parent_resmem || name_slice == b"reserved-memory";
                    sc.is_chosen = name_slice == b"chosen";
                    sc.is_aliases = name_slice == b"aliases";
                    sc.is_pcie = name_slice.starts_with(b"pcie@") || name_slice.starts_with(b"pci@");
                    sc.is_i2c_child = parent_is_i2c;
                    depth += 1;
                }
            }
            FDT_END_NODE => {
                if depth > 0 {
                    depth -= 1;
                    let sc = scopes[depth];
                    let reg0_base = if sc.reg_count > 0 { sc.regs[0].phys_addr } else { 0 };
                    let reg0_size = if sc.reg_count > 0 { sc.regs[0].size } else { 0 };

                    if sc.is_cpu && sc.name.starts_with(b"cpu@") {
                        cpu_cnt = cpu_cnt.saturating_add(1);
                        if sc.has_cpu_hw_id {
                            record_cpu_hw_id(sc.cpu_hw_id);
                        } else {
                            record_cpu_hw_id((cpu_cnt - 1) as u64);
                        }
                    }
                    if sc.is_memory && !sc.is_reserved_mem && sc.reg_count > 0 {
                        let mut mr = 0usize;
                        while mr < (sc.reg_count as usize) && handoff.region_count < handoff.regions.len() {
                            let r = sc.regs[mr];
                            if r.size > 0 {
                                handoff.regions[handoff.region_count] = MemRegion {
                                    base: r.phys_addr,
                                    length: r.size,
                                    kind: 1, // usable RAM from DTB
                                    _pad: 0,
                                };
                                handoff.region_count += 1;
                            }
                            mr += 1;
                        }
                    }
                    if sc.is_simple_fb && reg0_base != 0 && handoff.fb.phys_addr == 0 {
                        let w = sc.fb_width;
                        let h = sc.fb_height;
                        let stride_px = if sc.fb_stride_bytes >= 4 {
                            sc.fb_stride_bytes / 4
                        } else {
                            w
                        };
                        let fb_sz = if reg0_size > 0 {
                            reg0_size
                        } else {
                            (stride_px as u64).saturating_mul(h as u64).saturating_mul(4)
                        };
                        if w > 0 && h > 0 && fb_sz > 0 {
                            handoff.fb = FbInfo {
                                phys_addr: reg0_base,
                                size_bytes: fb_sz,
                                width: w,
                                height: h,
                                stride_pixels: stride_px,
                                pixel_format: sc.fb_format as u32,
                            };
                        }
                    }
                    if sc.is_intc && reg0_base != 0 && prof.intc_base == 0 {
                        prof.intc_base = reg0_base;
                    }
                    if sc.is_timer && reg0_base != 0 && prof.timer_base == 0 {
                        prof.timer_base = reg0_base;
                    }
                    if sc.is_pcie && reg0_base != 0 {
                        let ebus = if reg0_size >= 0x10_0000 {
                            let max_b = (reg0_size >> 20).saturating_sub(1).min(255) as u8;
                            sc.bus_end.min(max_b)
                        } else {
                            sc.bus_end
                        };
                        register_segment(
                            handoff,
                            prof,
                            PciSegmentDesc {
                                ecam_base: reg0_base,
                                segment_group: prof.segment_count as u16,
                                start_bus: sc.bus_start,
                                end_bus: ebus,
                                active: 1,
                                _pad: [0; 3],
                            },
                        );
                    }
                    if sc.is_serial && reg0_base != 0 && serial_cnt < serials.len() {
                        let mut cand = DtbSerialCand::empty();
                        cand.path_len = copy_trunc(&mut cand.path, &path_buf[..sc.path_len.min(path_buf.len())]);
                        cand.base = reg0_base;
                        serials[serial_cnt] = cand;
                        serial_cnt += 1;
                    }

                    if sc.phandle != 0 && reg0_base != 0 && phandle_cnt < phandles.len() {
                        phandles[phandle_cnt] = DtbPhandleReg {
                            phandle: sc.phandle,
                            base: reg0_base,
                            size: reg0_size.max(4096),
                        };
                        phandle_cnt += 1;
                    }

                    // Zero-Filter Rule: capture EVERY non-memory/non-cpu DTB node with `reg` or child I2C addr
                    if !sc.is_cpu && !sc.is_memory && !sc.is_reserved_mem && (sc.reg_count > 0 || sc.i2c_slave_addr != 0) {
                        let compat_sl = &sc.compat[..sc.compat_len];
                        let (cls, mut cc, mut sc_sub, mut pif) = classify_compat_triplet(compat_sl);
                        if sc.i2c_slave_addr != 0 || sc.hid_descr_addr != 0 {
                            cc = 0x09;
                            if sc_sub != 0x05 {
                                sc_sub = 0x04;
                                pif = 0x01;
                            }
                        } else if sc.is_simple_fb {
                            cc = 0x03;
                            sc_sub = 0x00;
                            pif = 0x00;
                        }
                        if (sc.clk_phandle != 0 || sc.rst_phandle != 0 || sc.pd_phandle != 0 || sc.pinctrl_phandle != 0)
                            && dep_cnt < deps.len()
                        {
                            deps[dep_cnt] = DtbPendingDep {
                                class_code: cc,
                                clk_ph: sc.clk_phandle,
                                rst_ph: sc.rst_phandle,
                                pd_ph: sc.pd_phandle,
                                pinctrl_ph: sc.pinctrl_phandle,
                            };
                            dep_cnt += 1;
                        }
                        if let Some(udev) = alloc_universal_device(handoff) {
                            udev.bus_type = BusType::DTBPlatform;
                            udev.category = if cls == DeviceClass::Unknown && cc == 0xFF {
                                DeviceCategory::UnknownOrCustom
                            } else {
                                DeviceCategory::KnownClass(cls)
                            };
                            udev.present = 1;
                            udev.irq_line = sc.irq_line;
                            udev.bar_count = sc.reg_count;
                            udev.bars = sc.regs;
                            udev.subsystem_id = sc.i2c_slave_addr;
                            udev.subsystem_vendor_id = sc.hid_descr_addr;
                            udev.class_code = cc;
                            udev.subclass = sc_sub;
                            udev.prog_if = pif;
                            if sc.compat_len > 0 {
                                udev.raw_identifier = sc.compat;
                            } else {
                                let _ = copy_trunc(&mut udev.raw_identifier, &sc.name[..sc.name_len]);
                            }
                            if !sc.is_pcie {
                                let udev_copy = *udev;
                                mirror_to_profile(prof, &udev_copy, cls);
                            }
                        }
                    }

                    path_used = sc.path_start;
                }
            }
            FDT_PROP => {
                if cur + 8 > struct_end {
                    break;
                }
                let plen = u32::from_be(unsafe { read_unaligned(base_ptr.add(cur).cast::<u32>()) }) as usize;
                let name_off = u32::from_be(unsafe { read_unaligned(base_ptr.add(cur + 4).cast::<u32>()) }) as usize;
                cur += 8;
                let Some(val_end) = cur.checked_add(plen) else {
                    break;
                };
                if val_end > struct_end {
                    break;
                }
                let Some(str_off) = off_strings.checked_add(name_off) else {
                    break;
                };
                if str_off >= strings_end {
                    let Some(aligned) = plen.checked_add(3).map(|v| v & !3) else {
                        break;
                    };
                    let Some(next_cur) = cur.checked_add(aligned) else {
                        break;
                    };
                    if next_cur <= cur && plen > 0 {
                        break;
                    }
                    cur = next_cur;
                    continue;
                }
                let val_ptr = unsafe { base_ptr.add(cur) };
                let str_ptr = unsafe { base_ptr.add(str_off) };
                let str_avail = strings_end - str_off;

                if depth > 0 {
                    let top = &mut scopes[depth - 1];
                    if cstr_eq_bounded(str_ptr, str_avail, b"#address-cells") && plen == 4 {
                        top.child_addr_cells = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) }).clamp(1, 4);
                    } else if cstr_eq_bounded(str_ptr, str_avail, b"#size-cells") && plen == 4 {
                        top.child_size_cells = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) }).min(4);
                    } else if cstr_eq_bounded(str_ptr, str_avail, b"device_type") {
                        let sl = unsafe { core::slice::from_raw_parts(val_ptr, plen) };
                        if slice_contains_any(sl, &[b"cpu"]) {
                            top.is_cpu = true;
                        } else if slice_contains_any(sl, &[b"memory"]) {
                            top.is_memory = true;
                        } else if slice_contains_any(sl, &[b"pci"]) {
                            top.is_pcie = true;
                        }
                    } else if cstr_eq_bounded(str_ptr, str_avail, b"compatible") {
                        let sl = unsafe { core::slice::from_raw_parts(val_ptr, plen) };
                        top.compat_len = copy_compatible_list(&mut top.compat, sl);
                        if slice_contains_any(sl, &[b"pci-host-ecam-generic", b"pci-host-cam-generic"]) {
                            top.is_pcie = true;
                        }
                        if slice_contains_any(
                            sl,
                            &[b"arm,gic-v3", b"arm,gic-400", b"arm,cortex-a15-gic", b"riscv,plic0", b"sifive,plic-1.0.0"],
                        ) {
                            top.is_intc = true;
                        }
                        if slice_contains_any(
                            sl,
                            &[b"riscv,clint0", b"sifive,clint0", b"arm,armv8-timer", b"arm,armv7-timer"],
                        ) {
                            top.is_timer = true;
                        }
                        if slice_contains_any(sl, &[b"arm,pl011", b"ns16550a", b"ns16550", b"snps,dw-apb-uart"]) {
                            top.is_serial = true;
                        }
                        if slice_contains_any(sl, &[b"hid-over-i2c", b"i2c-hid-of"]) {
                            top.is_i2c_child = true;
                        }
                        if slice_contains_any(sl, &[b"arm,psci"]) {
                            top.is_psci = true;
                        }
                        if slice_contains_any(sl, &[b"simple-framebuffer"]) {
                            top.is_simple_fb = true;
                        }
                    } else if top.is_psci && cstr_eq_bounded(str_ptr, str_avail, b"method") && plen > 0 {
                        let sl = unsafe { core::slice::from_raw_parts(val_ptr, plen) };
                        if slice_contains_any(sl, &[b"hvc"]) {
                            PSCI_CONDUIT_MODE.store(2, core::sync::atomic::Ordering::Release);
                        } else if slice_contains_any(sl, &[b"smc"]) {
                            PSCI_CONDUIT_MODE.store(1, core::sync::atomic::Ordering::Release);
                        }
                    } else if top.is_simple_fb && cstr_eq_bounded(str_ptr, str_avail, b"width") && plen == 4 {
                        top.fb_width = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                    } else if top.is_simple_fb && cstr_eq_bounded(str_ptr, str_avail, b"height") && plen == 4 {
                        top.fb_height = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                    } else if top.is_simple_fb && cstr_eq_bounded(str_ptr, str_avail, b"stride") && plen == 4 {
                        top.fb_stride_bytes = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                    } else if top.is_simple_fb && cstr_eq_bounded(str_ptr, str_avail, b"format") && plen > 0 {
                        let sl = unsafe { core::slice::from_raw_parts(val_ptr, plen) };
                        if slice_contains_any(sl, &[b"a8b8g8r8", b"x8b8g8r8"]) {
                            top.fb_format = 0; // RGBX
                        } else if slice_contains_any(sl, &[b"a8r8g8b8", b"x8r8g8b8"]) {
                            top.fb_format = 1; // BGRX
                        }
                    } else if cstr_eq_bounded(str_ptr, str_avail, b"hid-descr-addr") && plen == 4 {
                        top.hid_descr_addr = (u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) }) & 0xFFFF) as u16;
                    } else if cstr_eq_bounded(str_ptr, str_avail, b"reg") {
                        if top.is_cpu && plen >= 4 {
                            let id = if plen >= 8 {
                                read_be_cells(val_ptr, 0, 2)
                            } else {
                                read_be_cells(val_ptr, 0, 1)
                            };
                            top.cpu_hw_id = id;
                            top.has_cpu_hw_id = true;
                        } else if top.is_i2c_child && plen == 4 {
                            let slave = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                            top.i2c_slave_addr = (slave & 0x03FF) as u16;
                        } else {
                            let tuple_bytes = ((top.addr_cells + top.size_cells) as usize) * 4;
                            if tuple_bytes > 0 {
                                let mut off = 0usize;
                                let mut rcnt = 0usize;
                                while off + tuple_bytes <= plen && rcnt < MAX_MMIO_BARS {
                                    let base = read_be_cells(val_ptr, off, top.addr_cells);
                                    let sz = read_be_cells(val_ptr, off + (top.addr_cells as usize) * 4, top.size_cells);
                                    let is64 = top.addr_cells >= 2 || base > (u32::MAX as u64);
                                    top.regs[rcnt] = DeviceResource {
                                        phys_addr: base,
                                        size: sz,
                                        flags: ResFlags::MMIO
                                            | ResFlags::ACTIVE
                                            | if is64 { ResFlags::BIT64 } else { 0 },
                                        active: 1,
                                        is_io: 0,
                                        is_64bit: is64 as u8,
                                        is_prefetchable: 0,
                                    };
                                    rcnt += 1;
                                    off += tuple_bytes;
                                }
                                top.reg_count = rcnt as u8;
                            }
                        }
                    } else if (cstr_eq_bounded(str_ptr, str_avail, b"phandle")
                        || cstr_eq_bounded(str_ptr, str_avail, b"linux,phandle"))
                        && plen == 4
                    {
                        top.phandle = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                    } else if cstr_eq_bounded(str_ptr, str_avail, b"clocks") && plen >= 4 {
                        top.clk_phandle = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                    } else if cstr_eq_bounded(str_ptr, str_avail, b"resets") && plen >= 4 {
                        top.rst_phandle = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                    } else if cstr_eq_bounded(str_ptr, str_avail, b"power-domains") && plen >= 4 {
                        top.pd_phandle = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                    } else if (cstr_eq_bounded(str_ptr, str_avail, b"pinctrl-0")
                        || cstr_eq_bounded(str_ptr, str_avail, b"pinctrl"))
                        && plen >= 4
                    {
                        top.pinctrl_phandle = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                    } else if cstr_eq_bounded(str_ptr, str_avail, b"interrupts") && plen >= 4 {
                        top.irq_line = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                    } else if cstr_eq_bounded(str_ptr, str_avail, b"bus-range") && plen == 8 {
                        let b0 = u32::from_be(unsafe { read_unaligned(val_ptr.cast::<u32>()) });
                        let b1 = u32::from_be(unsafe { read_unaligned(val_ptr.add(4).cast::<u32>()) });
                        top.bus_start = b0.min(255) as u8;
                        top.bus_end = b1.min(255) as u8;
                    } else if top.is_chosen && cstr_eq_bounded(str_ptr, str_avail, b"linux,initrd-start") && (plen == 4 || plen == 8) {
                        let val = if plen == 8 {
                            read_be_cells(val_ptr, 0, 2)
                        } else {
                            read_be_cells(val_ptr, 0, 1)
                        };
                        DTB_INITRD_START.store(val, Ordering::Release);
                    } else if top.is_chosen && cstr_eq_bounded(str_ptr, str_avail, b"linux,initrd-end") && (plen == 4 || plen == 8) {
                        let val = if plen == 8 {
                            read_be_cells(val_ptr, 0, 2)
                        } else {
                            read_be_cells(val_ptr, 0, 1)
                        };
                        DTB_INITRD_END.store(val, Ordering::Release);
                    } else if top.is_chosen && cstr_eq_bounded(str_ptr, str_avail, b"stdout-path") && plen > 0 {
                        let raw = unsafe { core::slice::from_raw_parts(val_ptr, plen) };
                        let mut end = 0usize;
                        while end < raw.len() && raw[end] != 0 && raw[end] != b':' {
                            end += 1;
                        }
                        chosen_stdout_len = copy_trunc(&mut chosen_stdout, &raw[..end]);
                    } else if top.is_aliases && alias_cnt < aliases.len() && plen > 0 {
                        let key_slice = cstr_slice_bounded(str_ptr, str_avail);
                        let raw = unsafe { core::slice::from_raw_parts(val_ptr, plen) };
                        let mut end = 0usize;
                        while end < raw.len() && raw[end] != 0 {
                            end += 1;
                        }
                        let mut al = DtbAlias::empty();
                        al.key_len = copy_trunc(&mut al.key, key_slice);
                        al.path_len = copy_trunc(&mut al.path, &raw[..end]);
                        aliases[alias_cnt] = al;
                        alias_cnt += 1;
                    }
                }
                let Some(aligned) = plen.checked_add(3).map(|v| v & !3) else {
                    break;
                };
                let Some(next_cur) = cur.checked_add(aligned) else {
                    break;
                };
                if plen > 0 && next_cur <= cur {
                    break;
                }
                cur = next_cur;
            }
            FDT_NOP => {}
            FDT_END => break,
            _ => break,
        }
    }

    if cpu_cnt > 0 && prof.smp_cpu_count <= 1 {
        prof.smp_cpu_count = cpu_cnt.min(255) as u8;
    }

    if handoff.serial_base == 0 && serial_cnt > 0 {
        let mut target_path = [0u8; 64];
        let mut target_len = chosen_stdout_len;
        let _ = copy_trunc(&mut target_path, &chosen_stdout[..chosen_stdout_len]);
        if target_len > 0 && target_path[0] != b'/' {
            let mut a = 0usize;
            while a < alias_cnt {
                if aliases[a].key_len == target_len
                    && aliases[a].key[..target_len] == target_path[..target_len]
                {
                    target_len = copy_trunc(&mut target_path, &aliases[a].path[..aliases[a].path_len]);
                    break;
                }
                a += 1;
            }
        }
        let mut matched_base = 0u64;
        if target_len > 0 {
            let mut s = 0usize;
            while s < serial_cnt {
                let sp = &serials[s];
                if sp.path_len == target_len && sp.path[..target_len] == target_path[..target_len] {
                    matched_base = sp.base;
                    break;
                }
                s += 1;
            }
        }
        if matched_base == 0 {
            matched_base = serials[0].base;
        }
        if matched_base != 0 {
            handoff.serial_addr_space = 1;
            handoff.serial_base = matched_base;
        }
    }

    // Resolve Device Tree clocks / resets / power-domains / pinctrl phandles to physical MMIO controllers.
    let resolve_phandle = |ph: u32| -> Option<(u64, u64)> {
        if ph == 0 {
            return None;
        }
        let mut p = 0usize;
        while p < phandle_cnt {
            if phandles[p].phandle == ph && phandles[p].base != 0 {
                return Some((phandles[p].base, phandles[p].size));
            }
            p += 1;
        }
        None
    };
    let mut di = 0usize;
    while di < dep_cnt {
        let d = deps[di];
        if let Some((b, sz)) = resolve_phandle(d.pd_ph) {
            record_norm_hw_op(NormHwKind::DtbPowerDomain, d.class_code, b, sz);
        }
        if let Some((b, sz)) = resolve_phandle(d.clk_ph) {
            record_norm_hw_op(NormHwKind::DtbClock, d.class_code, b, sz);
        }
        if let Some((b, sz)) = resolve_phandle(d.rst_ph) {
            record_norm_hw_op(NormHwKind::DtbReset, d.class_code, b, sz);
        }
        if let Some((b, sz)) = resolve_phandle(d.pinctrl_ph) {
            record_norm_hw_op(NormHwKind::DtbPinctrl, d.class_code, b, sz);
        }
        di += 1;
    }
}

/// Probes real BAR size (32-bit/64-bit MMIO or 32-bit I/O Port) using `0xFFFF_FFFF` write-back
/// and safe Command register (`cfg + 0x04`) disable/restore.
unsafe fn probe_pci_bar_size(
    cfg: u64,
    bar_off: u64,
    bar_lo: u32,
    is_io: bool,
    is_64: bool,
    disable_decode: bool,
) -> u64 {
    let orig_cmd = unsafe { mmio_read_u32(cfg + 0x04) };
    if disable_decode {
        unsafe { mmio_write_u32(cfg + 0x04, orig_cmd & !0x0003) };
    }
    let orig_hi = if is_64 && !is_io {
        unsafe { mmio_read_u32(cfg + bar_off + 4) }
    } else {
        0
    };
    unsafe { mmio_write_u32(cfg + bar_off, 0xFFFF_FFFF) };
    if is_64 && !is_io {
        unsafe { mmio_write_u32(cfg + bar_off + 4, 0xFFFF_FFFF) };
    }
    let mask_lo = unsafe { mmio_read_u32(cfg + bar_off) };
    let mask_hi = if is_64 && !is_io {
        unsafe { mmio_read_u32(cfg + bar_off + 4) }
    } else {
        0xFFFF_FFFF
    };
    // Restore original BAR value(s) before re-enabling Command decode bits.
    unsafe { mmio_write_u32(cfg + bar_off, bar_lo) };
    if is_64 && !is_io {
        unsafe { mmio_write_u32(cfg + bar_off + 4, orig_hi) };
    }
    if disable_decode {
        unsafe { mmio_write_u32(cfg + 0x04, orig_cmd) };
    }

    if is_io {
        let mask_io = (mask_lo & 0xFFFF_FFFC) | 0xFFFF_0000;
        if mask_io == 0 || mask_io == 0xFFFF_FFFC {
            8
        } else {
            ((!mask_io).wrapping_add(1) as u64).clamp(4, 0x1000)
        }
    } else if is_64 {
        let mask64 = ((mask_hi as u64) << 32) | ((mask_lo & 0xFFFF_FFF0) as u64);
        if mask64 == 0 || mask64 == u64::MAX {
            0x1000
        } else {
            (!mask64).wrapping_add(1).clamp(0x1000, 0x4000_0000)
        }
    } else {
        let mask32 = mask_lo & 0xFFFF_FFF0;
        if mask32 == 0 || mask32 == 0xFFFF_FFF0 {
            0x1000
        } else {
            ((!mask32).wrapping_add(1) as u64).clamp(0x1000, 0x4000_0000)
        }
    }
}

fn write_hex4(dst: &mut [u8], pos: &mut usize, v: u16) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    if *pos + 4 <= dst.len() {
        dst[*pos] = HEX[((v >> 12) & 0xF) as usize];
        dst[*pos + 1] = HEX[((v >> 8) & 0xF) as usize];
        dst[*pos + 2] = HEX[((v >> 4) & 0xF) as usize];
        dst[*pos + 3] = HEX[(v & 0xF) as usize];
        *pos += 4;
    }
}

fn format_pci_raw_ident(
    dst: &mut [u8; 64],
    vid: u16,
    did: u16,
    cc: u8,
    sc: u8,
    pif: u8,
) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let prefix = b"PCI\\VEN_";
    let mut pos = copy_trunc(dst, prefix);
    write_hex4(dst, &mut pos, vid);
    pos += copy_trunc(&mut dst[pos..], b"&DEV_");
    write_hex4(dst, &mut pos, did);
    pos += copy_trunc(&mut dst[pos..], b"&CC_");
    if pos + 6 <= dst.len() {
        dst[pos] = HEX[(cc >> 4) as usize];
        dst[pos + 1] = HEX[(cc & 0xF) as usize];
        dst[pos + 2] = HEX[(sc >> 4) as usize];
        dst[pos + 3] = HEX[(sc & 0xF) as usize];
        dst[pos + 4] = HEX[(pif >> 4) as usize];
        dst[pos + 5] = HEX[(pif & 0xF) as usize];
    }
}

/// Traverses PCIe Capabilities list for Power Management (0x01), MSI (0x05),
/// MSI-X (0x11), Vendor-Specific (0x09), and total capability count.
/// When a device sits in D3hot (`PMCSR[1:0] == 0b11`), transitions it to D0 (`0b00`)
/// with a settle delay before any driver accesses BAR MMIO/DMA.
unsafe fn scan_pcie_caps(cfg: u64, status_word: u16) -> (u8, u8, u8, u8, u16) {
    if (status_word & 0x0010) == 0 {
        return (0, 0, 0, 0, 0);
    }
    let mut cap_ptr = (unsafe { mmio_read_u32(cfg + 0x34) } & 0xFC) as u8;
    let mut msi_off = 0u8;
    let mut msix_off = 0u8;
    let mut vendor_off = 0u8;
    let mut pm_off = 0u8;
    let mut cap_count = 0u8;
    let mut msix_vectors = 0u16;
    let mut visited = [0u64; 1]; // tracks offsets >> 2 (0..63)

    let mut steps = 0usize;
    while cap_ptr >= 0x40 && steps < 48 {
        let slot = ((cap_ptr >> 2) & 0x3F) as usize;
        if (visited[0] & (1u64 << slot)) != 0 {
            break;
        }
        visited[0] |= 1u64 << slot;
        // SAFETY: Valid PCI config offset `>= 0x40` inside 4KB ECAM config space.
        let hdr = unsafe { mmio_read_u32(cfg + cap_ptr as u64) };
        let cap_id = (hdr & 0xFF) as u8;
        let next = ((hdr >> 8) & 0xFC) as u8;
        cap_count = cap_count.saturating_add(1);
        match cap_id {
            0x01 if pm_off == 0 => pm_off = cap_ptr,
            0x05 if msi_off == 0 => msi_off = cap_ptr,
            0x09 if vendor_off == 0 => vendor_off = cap_ptr,
            0x11 if msix_off == 0 => {
                msix_off = cap_ptr;
                let ctrl = ((hdr >> 16) & 0xFFFF) as u16;
                msix_vectors = (ctrl & 0x07FF).saturating_add(1);
            }
            _ => {}
        }
        cap_ptr = next;
        steps += 1;
    }

    if pm_off != 0 {
        let pmcsr_addr = cfg + (pm_off as u64) + 4;
        // SAFETY: PCI PM capability guarantees PMCSR DWORD at `cap_ptr + 4`.
        let pmcsr = unsafe { mmio_read_u32(pmcsr_addr) };
        if (pmcsr & 0x0003) != 0 {
            // Transition D3hot/D2/D1 -> D0 (bits [1:0] = 0b00) and clear PME_Status (bit 15 W1C).
            let target = (pmcsr & !0x0003) | (pmcsr & (1 << 15));
            unsafe { mmio_write_u32(pmcsr_addr, target) };
            // PCIe spec recommends >=10ms D3hot->D0 settle; use bounded spin delay during boot.
            let mut settle = 0u32;
            while settle < 50_000 {
                core::hint::spin_loop();
                settle += 1;
            }
            let _ = unsafe { mmio_read_u32(pmcsr_addr) };
        }
    }

    (msi_off, msix_off, vendor_off, cap_count, msix_vectors)
}

/// Enables IOSE (`0x0001`), MSE (`0x0002`), and BME (`0x0004`) in PCI Command (`cfg + 0x04`)
/// with read-back verification before any driver accesses MMIO or submits DMA.
unsafe fn enable_pci_command_bits(cfg: u64, hdr_type: u8, has_io_bar: bool, has_mem_bar: bool) {
    let is_bridge = (hdr_type & 0x7F) != 0;
    let mut want: u32 = 0;
    if has_io_bar {
        want |= 0x0001; // IOSE
    }
    if has_mem_bar || is_bridge {
        want |= 0x0002; // MSE
    }
    if !is_bridge && (has_mem_bar || has_io_bar) {
        want |= 0x0004; // BME
    }
    if want == 0 {
        return;
    }
    // SAFETY: Standard PCI Command register occupies low 16 bits of offset `0x04`.
    let orig = unsafe { mmio_read_u32(cfg + 0x04) };
    let desired_cmd = (orig & 0xFFFF) | want;
    if desired_cmd != (orig & 0xFFFF) {
        unsafe { mmio_write_u32(cfg + 0x04, desired_cmd) };
        // Read-back verification (PCI ordering flush).
        let _verify = unsafe { mmio_read_u32(cfg + 0x04) } & 0xFFFF;
    }
}

fn scan_pcie_segment(
    seg: PciSegmentDesc,
    fb_phys: u64,
    fb_size: u64,
    handoff: &mut BootHandoff,
    prof: &mut SavedHardwareProfile,
) {
    if seg.active == 0 || seg.ecam_base == 0 || seg.start_bus > seg.end_bus {
        return;
    }
    let mut bus: u8 = seg.start_bus;
    loop {
        let mut dev: u8 = 0;
        while dev < 32 {
            let mut func: u8 = 0;
            while func < 8 {
                if (handoff.device_count as usize) >= MAX_UNIVERSAL_DEVICES {
                    return;
                }
                let bus_off = (bus.saturating_sub(seg.start_bus)) as u64;
                let Some(cfg) = seg
                    .ecam_base
                    .checked_add(bus_off << 20)
                    .and_then(|v| v.checked_add((dev as u64) << 15))
                    .and_then(|v| v.checked_add((func as u64) << 12))
                else {
                    return;
                };
                if !is_valid_probe_phys_addr(cfg, 4096, handoff, false) {
                    if func == 0 {
                        break;
                    }
                    func += 1;
                    continue;
                }
                // SAFETY: Reading PCIe ECAM configuration register 0 via fault-guarded probe.
                let vid_did = unsafe { mmio_read_u32(cfg) };
                let vendor_id = (vid_did & 0xFFFF) as u16;
                let device_id = ((vid_did >> 16) & 0xFFFF) as u16;
                if vid_did == 0xFFFF_FFFF || vendor_id == 0xFFFF || vendor_id == 0x0000 {
                    if func == 0 {
                        break;
                    }
                    func += 1;
                    continue;
                }

                let cmd_status = unsafe { mmio_read_u32(cfg + 0x04) };
                let status_word = ((cmd_status >> 16) & 0xFFFF) as u16;
                let class_reg = unsafe { mmio_read_u32(cfg + 0x08) };
                let revision_id = (class_reg & 0xFF) as u8;
                let prog_if = ((class_reg >> 8) & 0xFF) as u8;
                let subclass = ((class_reg >> 16) & 0xFF) as u8;
                let class_code = ((class_reg >> 24) & 0xFF) as u8;
                let hdr_type = ((unsafe { mmio_read_u32(cfg + 0x0C) } >> 16) & 0xFF) as u8;
                let irq_reg = unsafe { mmio_read_u32(cfg + 0x3C) };
                let irq_line = (irq_reg & 0xFF) as u32;
                let irq_pin = ((irq_reg >> 8) & 0xFF) as u8;

                let (subsys_vid, subsys_id) = if (hdr_type & 0x7F) == 0 {
                    let ss = unsafe { mmio_read_u32(cfg + 0x2C) };
                    ((ss & 0xFFFF) as u16, ((ss >> 16) & 0xFFFF) as u16)
                } else {
                    (0, 0)
                };

                let (msi_off, msix_off, vendor_off, cap_cnt, msix_vecs) =
                    unsafe { scan_pcie_caps(cfg, status_word) };

                let logical = classify_pci(class_code, subclass, prog_if);

                let mut bars = [DeviceResource::empty(); MAX_MMIO_BARS];
                let mut bar_cnt = 0u8;
                let mut has_io_bar = false;
                let mut has_mem_bar = false;
                let max_bars_for_hdr = if (hdr_type & 0x7F) == 0 { MAX_MMIO_BARS } else { 2 };
                let mut bar_idx = 0usize;
                while bar_idx < max_bars_for_hdr {
                    let bar_off = (0x10 + bar_idx * 4) as u64;
                    let bar_lo = unsafe { mmio_read_u32(cfg + bar_off) };
                    if bar_lo != 0 {
                        let is_io = (bar_lo & 0x1) != 0;
                        let is_64 = !is_io && ((bar_lo >> 1) & 0x3) == 0x2;
                        let phys = if is_io {
                            (bar_lo & 0xFFFF_FFFC) as u64
                        } else if is_64 && bar_idx + 1 < max_bars_for_hdr {
                            let bar_hi = unsafe { mmio_read_u32(cfg + bar_off + 4) };
                            ((bar_hi as u64) << 32) | ((bar_lo & 0xFFFF_FFF0) as u64)
                        } else {
                            (bar_lo & 0xFFFF_FFF0) as u64
                        };
                        if phys != 0 {
                            if is_io {
                                has_io_bar = true;
                            } else {
                                has_mem_bar = true;
                            }
                            let is_active_gop = !is_io && class_code == 0x03 && fb_phys != 0 && phys == fb_phys;
                            let is_bridge = (hdr_type & 0x7F) != 0;
                            let bar_sz = if is_active_gop {
                                fb_size.max(0x10000)
                            } else if is_bridge {
                                0x1000
                            } else {
                                // SAFETY: Safely probes 32/64-bit MMIO or I/O BAR size with restore.
                                unsafe { probe_pci_bar_size(cfg, bar_off, bar_lo, is_io, is_64, true) }
                            };
                            let prefetch = if !is_io && ((bar_lo >> 3) & 0x1) != 0 { 1 } else { 0 };
                            let bslot = bar_cnt as usize;
                            if bslot < MAX_MMIO_BARS {
                                let flags = ResFlags::ACTIVE
                                    | if is_io { ResFlags::IO_PORT } else { ResFlags::MMIO }
                                    | if prefetch != 0 { ResFlags::PREFETCHABLE } else { 0 }
                                    | if is_64 { ResFlags::BIT64 } else { 0 };
                                bars[bslot] = DeviceResource {
                                    phys_addr: phys,
                                    size: bar_sz,
                                    flags,
                                    active: 1,
                                    is_io: is_io as u8,
                                    is_64bit: is_64 as u8,
                                    is_prefetchable: prefetch,
                                };
                                bar_cnt += 1;
                            }
                        }
                        if is_64 {
                            bar_idx += 2;
                            continue;
                        }
                    }
                    bar_idx += 1;
                }

                // Enable IOSE/MSE/BME with read-back verification before driver MMIO/DMA.
                // Skip toggling active GOP decode off/on by only OR-ing missing bits.
                unsafe { enable_pci_command_bits(cfg, hdr_type, has_io_bar, has_mem_bar) };

                // Zero-Filter Rule: append EVERY PCIe device (known OR Class 0xFF / custom FPGA)
                if let Some(udev) = alloc_universal_device(handoff) {
                    udev.category = if logical == DeviceClass::Unknown {
                        DeviceCategory::UnknownOrCustom
                    } else {
                        DeviceCategory::KnownClass(logical)
                    };
                    udev.bus_type = BusType::PCIe;
                    udev.present = 1;
                    udev.bus = bus;
                    udev.device = dev;
                    udev.function = func;
                    udev.class_code = class_code;
                    udev.subclass = subclass;
                    udev.prog_if = prog_if;
                    udev.revision_id = revision_id;
                    udev.bar_count = bar_cnt;
                    udev.irq_pin = irq_pin;
                    udev.segment_group = seg.segment_group;
                    udev.vendor_id = vendor_id;
                    udev.device_id = device_id;
                    udev.subsystem_vendor_id = subsys_vid;
                    udev.subsystem_id = subsys_id;
                    udev.msi_offset = msi_off;
                    udev.msix_offset = msix_off;
                    udev.vendor_cap_offset = vendor_off;
                    udev.raw_config_cap_count = cap_cnt;
                    udev.irq_line = irq_line;
                    udev.bars = bars;
                    format_pci_raw_ident(
                        &mut udev.raw_identifier,
                        vendor_id,
                        device_id,
                        class_code,
                        subclass,
                        prog_if,
                    );
                    let udev_copy = *udev;
                    mirror_to_profile(prof, &udev_copy, logical);
                    if (prof.node_count as usize) > 0 && msix_vecs > 0 {
                        let pn = (prof.node_count as usize) - 1;
                        prof.nodes[pn].msi_x_count = msix_vecs;
                    }
                }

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

/// Sorts discovered memory regions by base address and merges adjacent/overlapping same-kind blocks.
pub fn normalize_and_merge_regions(handoff: &mut BootHandoff) {
    let n = handoff.region_count.min(handoff.regions.len());
    if n <= 1 {
        return;
    }
    // Insertion sort by `base` (max 128 elements, zero heap)
    let mut i = 1usize;
    while i < n {
        let key = handoff.regions[i];
        let mut j = i;
        while j > 0 && handoff.regions[j - 1].base > key.base {
            handoff.regions[j] = handoff.regions[j - 1];
            j -= 1;
        }
        handoff.regions[j] = key;
        i += 1;
    }
    let mut out = 0usize;
    let mut k = 0usize;
    while k < n {
        let cur = handoff.regions[k];
        if cur.length == 0 || cur.kind == 0 {
            k += 1;
            continue;
        }
        if out > 0 {
            let prev = &mut handoff.regions[out - 1];
            let prev_end = prev.base.saturating_add(prev.length);
            if prev.kind == cur.kind && prev_end >= cur.base {
                let cur_end = cur.base.saturating_add(cur.length);
                if cur_end > prev_end {
                    prev.length = cur_end.saturating_sub(prev.base);
                }
                k += 1;
                continue;
            }
        }
        handoff.regions[out] = cur;
        out += 1;
        k += 1;
    }
    handoff.region_count = out;
}

/// Initializes `SavedHardwareProfile` in-place (zero 14 KB stack temporary).
pub fn init_profile_in_place(handoff: &mut BootHandoff, isa: IsaKind, prof: &mut SavedHardwareProfile) {
    // SAFETY: All-zero representation is valid for `SavedHardwareProfile` fields before header init.
    unsafe {
        write_bytes(
            (prof as *mut SavedHardwareProfile).cast::<u8>(),
            0,
            core::mem::size_of::<SavedHardwareProfile>(),
        );
    }
    prof.magic = AHWP9_MAGIC;
    prof.version = 9;
    prof.isa = isa;
    prof.smp_cpu_count = 1;
    prof.generation = 1;
    prof.fb = handoff.fb;

    normalize_and_merge_regions(handoff);
    handoff.acpi_table_count = 0;
    handoff.device_count = 0;
}

/// Stage `[SCAN-2]`: Parses ACPI tables (XSDT/RSDT/MCFG/MADT/HPET/SPCR/DSDT/SSDT AML) and DTB.
pub fn scan_acpi_and_dtb(handoff: &mut BootHandoff, prof: &mut SavedHardwareProfile) {
    if handoff.rsdp_phys != 0 {
        parse_acpi_tables(handoff.rsdp_phys, handoff, prof);
    }
    if handoff.dtb_phys != 0 {
        parse_dtb_full(handoff.dtb_phys, handoff, prof);
    }
}

#[cfg(target_arch = "x86_64")]
const LEGACY_PCI_ADDR_PORT: u16 = (0x0Cu16 << 8) | 0xF8;
#[cfg(target_arch = "x86_64")]
const LEGACY_PCI_DATA_PORT: u16 = (0x0Cu16 << 8) | 0xFC;

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn legacy_pci_cfg_read_u32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    let addr: u32 = 0x8000_0000
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | ((offset as u32) & 0xFC);
    let val: u32;
    // SAFETY: Standard x86_64 PCI Configuration Mechanism #1 (addr/data ports).
    unsafe {
        core::arch::asm!(
            "out dx, eax",
            in("dx") LEGACY_PCI_ADDR_PORT,
            in("eax") addr,
            options(nomem, nostack, preserves_flags),
        );
        core::arch::asm!(
            "in eax, dx",
            in("dx") LEGACY_PCI_DATA_PORT,
            out("eax") val,
            options(nomem, nostack, preserves_flags),
        );
    }
    val
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn legacy_pci_cfg_write_u32(bus: u8, dev: u8, func: u8, offset: u8, val: u32) {
    let addr: u32 = 0x8000_0000
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | ((offset as u32) & 0xFC);
    // SAFETY: Standard x86_64 PCI Configuration Mechanism #1 (addr/data ports).
    unsafe {
        core::arch::asm!(
            "out dx, eax",
            in("dx") LEGACY_PCI_ADDR_PORT,
            in("eax") addr,
            options(nomem, nostack, preserves_flags),
        );
        core::arch::asm!(
            "out dx, eax",
            in("dx") LEGACY_PCI_DATA_PORT,
            in("eax") val,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Legacy x86_64 PCI configuration scan fallback when ACPI `MCFG` is absent.
fn scan_legacy_pci_fallback(
    fb_phys: u64,
    fb_size: u64,
    handoff: &mut BootHandoff,
    prof: &mut SavedHardwareProfile,
) {
    #[cfg(target_arch = "x86_64")]
    {
        let mut bus: u16 = 0;
        while bus < 16 {
            let mut dev: u8 = 0;
            while dev < 32 {
                let mut func: u8 = 0;
                while func < 8 {
                    if (handoff.device_count as usize) >= MAX_UNIVERSAL_DEVICES {
                        return;
                    }
                    let vid_did = unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, 0x00) };
                    let vendor_id = (vid_did & 0xFFFF) as u16;
                    let device_id = ((vid_did >> 16) & 0xFFFF) as u16;
                    if vid_did == 0xFFFF_FFFF || vendor_id == 0xFFFF || vendor_id == 0x0000 {
                        if func == 0 {
                            break;
                        }
                        func += 1;
                        continue;
                    }
                    let cmd_status = unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, 0x04) };
                    let status_word = ((cmd_status >> 16) & 0xFFFF) as u16;
                    let class_reg = unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, 0x08) };
                    let revision_id = (class_reg & 0xFF) as u8;
                    let prog_if = ((class_reg >> 8) & 0xFF) as u8;
                    let subclass = ((class_reg >> 16) & 0xFF) as u8;
                    let class_code = ((class_reg >> 24) & 0xFF) as u8;
                    let hdr_type = ((unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, 0x0C) } >> 16) & 0xFF) as u8;
                    let irq_reg = unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, 0x3C) };
                    let irq_line = (irq_reg & 0xFF) as u32;
                    let irq_pin = ((irq_reg >> 8) & 0xFF) as u8;

                    let mut msi_off = 0u8;
                    let mut msix_off = 0u8;
                    let mut vendor_off = 0u8;
                    let mut pm_off = 0u8;
                    let mut cap_cnt = 0u8;
                    let mut msix_vecs = 0u16;
                    if (status_word & 0x0010) != 0 {
                        let mut cp = (unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, 0x34) } & 0xFC) as u8;
                        let mut visited = 0u64;
                        let mut steps = 0usize;
                        while cp >= 0x40 && steps < 48 {
                            let slot = ((cp >> 2) & 0x3F) as usize;
                            if (visited & (1u64 << slot)) != 0 {
                                break;
                            }
                            visited |= 1u64 << slot;
                            let ch = unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, cp) };
                            let cid = (ch & 0xFF) as u8;
                            cap_cnt = cap_cnt.saturating_add(1);
                            match cid {
                                0x01 if pm_off == 0 => pm_off = cp,
                                0x05 if msi_off == 0 => msi_off = cp,
                                0x09 if vendor_off == 0 => vendor_off = cp,
                                0x11 if msix_off == 0 => {
                                    msix_off = cp;
                                    msix_vecs = (((ch >> 16) & 0x07FF) as u16).saturating_add(1);
                                }
                                _ => {}
                            }
                            cp = ((ch >> 8) & 0xFC) as u8;
                            steps += 1;
                        }
                    }
                    if pm_off != 0 {
                        let pmcsr = unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, pm_off.wrapping_add(4)) };
                        if (pmcsr & 0x0003) != 0 {
                            unsafe {
                                legacy_pci_cfg_write_u32(
                                    bus as u8,
                                    dev,
                                    func,
                                    pm_off.wrapping_add(4),
                                    (pmcsr & !0x0003) | (pmcsr & (1 << 15)),
                                );
                            }
                            let mut settle = 0u32;
                            while settle < 50_000 {
                                core::hint::spin_loop();
                                settle += 1;
                            }
                        }
                    }

                    let mut bars = [DeviceResource::empty(); MAX_MMIO_BARS];
                    let mut bar_cnt = 0u8;
                    let mut has_io = false;
                    let mut has_mem = false;
                    let max_b = if (hdr_type & 0x7F) == 0 { MAX_MMIO_BARS } else { 2 };
                    let mut bi = 0usize;
                    while bi < max_b {
                        let off = (0x10 + bi * 4) as u8;
                        let blo = unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, off) };
                        if blo != 0 {
                            let is_io = (blo & 0x1) != 0;
                            let is_64 = !is_io && ((blo >> 1) & 0x3) == 0x2;
                            let phys = if is_io {
                                (blo & 0xFFFF_FFFC) as u64
                            } else if is_64 && bi + 1 < max_b {
                                let bhi = unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, off + 4) };
                                ((bhi as u64) << 32) | ((blo & 0xFFFF_FFF0) as u64)
                            } else {
                                (blo & 0xFFFF_FFF0) as u64
                            };
                            if phys != 0 {
                                if is_io { has_io = true; } else { has_mem = true; }
                                let is_gop = !is_io && class_code == 0x03 && fb_phys != 0 && phys == fb_phys;
                                let bar_sz = if is_gop { fb_size.max(0x10000) } else if is_io { 0x100 } else { 0x4000 };
                                let prefetch = if !is_io && ((blo >> 3) & 0x1) != 0 { 1 } else { 0 };
                                let slot = bar_cnt as usize;
                                if slot < MAX_MMIO_BARS {
                                    bars[slot] = DeviceResource {
                                        phys_addr: phys,
                                        size: bar_sz,
                                        flags: ResFlags::ACTIVE
                                            | if is_io { ResFlags::IO_PORT } else { ResFlags::MMIO }
                                            | if prefetch != 0 { ResFlags::PREFETCHABLE } else { 0 }
                                            | if is_64 { ResFlags::BIT64 } else { 0 },
                                        active: 1,
                                        is_io: is_io as u8,
                                        is_64bit: is_64 as u8,
                                        is_prefetchable: prefetch,
                                    };
                                    bar_cnt += 1;
                                }
                            }
                            if is_64 {
                                bi += 2;
                                continue;
                            }
                        }
                        bi += 1;
                    }

                    let is_bridge = (hdr_type & 0x7F) != 0;
                    let mut want = 0u32;
                    if has_io { want |= 0x0001; }
                    if has_mem || is_bridge { want |= 0x0002; }
                    if !is_bridge && (has_mem || has_io) { want |= 0x0004; }
                    if want != 0 {
                        let new_cmd = (cmd_status & 0xFFFF) | want;
                        if new_cmd != (cmd_status & 0xFFFF) {
                            unsafe { legacy_pci_cfg_write_u32(bus as u8, dev, func, 0x04, new_cmd) };
                            let _ = unsafe { legacy_pci_cfg_read_u32(bus as u8, dev, func, 0x04) };
                        }
                    }

                    let logical = classify_pci(class_code, subclass, prog_if);
                    if let Some(udev) = alloc_universal_device(handoff) {
                        udev.category = if logical == DeviceClass::Unknown {
                            DeviceCategory::UnknownOrCustom
                        } else {
                            DeviceCategory::KnownClass(logical)
                        };
                        udev.bus_type = BusType::PCIe;
                        udev.present = 1;
                        udev.bus = bus as u8;
                        udev.device = dev;
                        udev.function = func;
                        udev.class_code = class_code;
                        udev.subclass = subclass;
                        udev.prog_if = prog_if;
                        udev.revision_id = revision_id;
                        udev.bar_count = bar_cnt;
                        udev.irq_pin = irq_pin;
                        udev.segment_group = 0;
                        udev.vendor_id = vendor_id;
                        udev.device_id = device_id;
                        udev.msi_offset = msi_off;
                        udev.msix_offset = msix_off;
                        udev.vendor_cap_offset = vendor_off;
                        udev.raw_config_cap_count = cap_cnt;
                        udev.irq_line = irq_line;
                        udev.bars = bars;
                        format_pci_raw_ident(&mut udev.raw_identifier, vendor_id, device_id, class_code, subclass, prog_if);
                        let udev_copy = *udev;
                        mirror_to_profile(prof, &udev_copy, logical);
                        if (prof.node_count as usize) > 0 && msix_vecs > 0 {
                            let pn = (prof.node_count as usize) - 1;
                            prof.nodes[pn].msi_x_count = msix_vecs;
                        }
                    }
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
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (fb_phys, fb_size, handoff, prof);
    }
}

/// Stage `[SCAN-3]`: Scans PCIe ECAM segments, falls back to legacy PCI config scan on x86_64
/// when ACPI `MCFG` is absent, adds GOP fallback if empty, probes direct PS/2, and seals `AHWP9`.
pub fn scan_pcie_and_direct(handoff: &mut BootHandoff, prof: &mut SavedHardwareProfile) {
    let mut s = 0usize;
    while s < prof.segment_count as usize && s < MAX_PCIE_SEGMENTS {
        let seg = prof.segments[s];
        scan_pcie_segment(seg, handoff.fb.phys_addr, handoff.fb.size_bytes, handoff, prof);
        s += 1;
    }
    if prof.segment_count == 0 {
        scan_legacy_pci_fallback(handoff.fb.phys_addr, handoff.fb.size_bytes, handoff, prof);
    }

    let fb = handoff.fb;
    if prof.node_count == 0 && fb.phys_addr != 0 {
        let node = &mut prof.nodes[0];
        node.logical_class = DeviceClass::DisplayGpu;
        node.present = 1;
        node.bar_count = 1;
        node.bars[0] = MmioBar {
            phys_addr: fb.phys_addr,
            size: fb.size_bytes,
            is_prefetchable: 1,
            is_64bit: 1,
            active: 1,
            _pad: 0,
        };
        prof.node_count = 1;

        if let Some(udev) = alloc_universal_device(handoff) {
            udev.category = DeviceCategory::KnownClass(DeviceClass::DisplayGpu);
            udev.bus_type = BusType::CustomMmio;
            udev.present = 1;
            udev.bar_count = 1;
            let _ = copy_trunc(&mut udev.raw_identifier, b"UEFI\\GOP_FRAMEBUFFER");
            udev.bars[0] = DeviceResource {
                phys_addr: fb.phys_addr,
                size: fb.size_bytes,
                flags: ResFlags::MMIO | ResFlags::PREFETCHABLE | ResFlags::BIT64 | ResFlags::ACTIVE,
                active: 1,
                is_io: 0,
                is_64bit: 1,
                is_prefetchable: 1,
            };
        }
    }

    // Direct boot-time PS/2 i8042 probe (x86_64) so legacy keyboard/mouse work even without ACPI _HID.
    probe_direct_ps2_i8042_into(handoff, Some(prof));
    prof.seal();
}

/// Validates a disk-loaded `SavedHardwareProfile` using static BSS scratch (zero 14 KB stack copy).
pub fn verify_saved_profile_bytes(ptr: *const u8, len: usize, expected_crc: u32) -> bool {
    let need = core::mem::size_of::<SavedHardwareProfile>();
    if ptr.is_null() || len < need {
        return false;
    }
    // SAFETY: Single-core UEFI bootstrapper; `SCRATCH_PROF_BSS` is 8-byte aligned and sized for `SavedHardwareProfile`.
    unsafe {
        let scratch = (*SCRATCH_PROF_BSS.0.get()).0.as_mut_ptr();
        copy_nonoverlapping(ptr, scratch, need);
        let prof = &*scratch.cast::<SavedHardwareProfile>();
        prof.verify() && prof.crc32 == expected_crc
    }
}

/// Safely probes the x86_64 i8042 PS/2 controller ports (`0x64` status / `0x60` data).
/// Never writes destructive commands at scan time; registers a `DirectPort` device entry
/// when the controller responds cleanly (status != `0xFF`).
pub fn probe_direct_ps2_i8042(handoff: &mut BootHandoff) {
    probe_direct_ps2_i8042_into(handoff, None);
}

fn probe_direct_ps2_i8042_into(
    handoff: &mut BootHandoff,
    prof_opt: Option<&mut SavedHardwareProfile>,
) {
    #[cfg(target_arch = "x86_64")]
    {
        if has_device_identifier(handoff, BusType::LegacyIsa, b"DIRECT\\PS2_I8042") {
            return;
        }
        let status: u8;
        // SAFETY: Reading i8042 status port (0x64) is non-destructive on x86_64.
        unsafe {
            core::arch::asm!(
                "in al, dx",
                in("dx") 0x64u16,
                out("al") status,
                options(nomem, nostack, preserves_flags),
            );
        }
        if status == 0xFF {
            return;
        }
        if let Some(udev) = alloc_universal_device(handoff) {
            udev.bus_type = BusType::LegacyIsa;
            udev.category = DeviceCategory::KnownClass(DeviceClass::UsbHid);
            udev.class_code = 0x09;
            udev.subclass = 0x00;
            udev.prog_if = 0x00;
            udev.present = 1;
            udev.irq_line = 1;
            udev.bar_count = 2;
            udev.bars[0] = DeviceResource {
                phys_addr: 0x60,
                size: 1,
                flags: ResFlags::IO_PORT | ResFlags::ACTIVE,
                active: 1,
                is_io: 1,
                is_64bit: 0,
                is_prefetchable: 0,
            };
            udev.bars[1] = DeviceResource {
                phys_addr: 0x64,
                size: 1,
                flags: ResFlags::IO_PORT | ResFlags::ACTIVE,
                active: 1,
                is_io: 1,
                is_64bit: 0,
                is_prefetchable: 0,
            };
            let _ = copy_trunc(&mut udev.raw_identifier, b"DIRECT\\PS2_I8042");
            let udev_copy = *udev;
            if let Some(prof) = prof_opt {
                mirror_to_profile(prof, &udev_copy, DeviceClass::UsbHid);
            }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (handoff, prof_opt);
    }
}

/// Kernel-side Universal Hardware Normalization invoked immediately before calling any
/// standalone `.adm` driver entry:
/// 1. Ensures ACPI `_PS0` / `PowerResource` and DTB `power-domains`/`clocks`/`resets`/`pinctrl`
///    controllers for the target device class are powered on and ungated.
/// 2. Re-verifies PCIe `D3 -> D0` (`PMCSR`) and `COMMAND` (`IOSE | MSE | BME`) decode bits
///    for matching devices so every `.adm` driver receives ready, power-on hardware.
#[inline(never)]
pub fn normalize_device_hardware_for_class(
    handoff: &BootHandoff,
    prof: &SavedHardwareProfile,
    target_class: u8,
) {
    // Stage 1: Enable discovered DTB clocks / resets / power-domains / pinctrl and ACPI _PS0 gates.
    let cnt = NORM_HW_COUNT.load(Ordering::Acquire).min(MAX_NORM_HW_OPS);
    // SAFETY: Serialized loader execution around driver initialization.
    let ops = unsafe { &mut *NORM_HW_OPS.0.get() };
    let mut oi = 0usize;
    while oi < cnt {
        let op = &mut ops[oi];
        if op.applied == 0
            && (target_class == 0xFF || op.class_code == target_class || op.class_code == 0xFF)
            && is_valid_probe_phys_addr(op.mmio_phys, 4, handoff, false)
        {
            if let Some(cur) = crate::trap::safe_mmio_read_u32(op.mmio_phys) {
                if cur != 0xFFFF_FFFF && (cur & 0x1) == 0 && op.kind != NormHwKind::DtbReset {
                    let _ = crate::trap::safe_mmio_write_u32(op.mmio_phys, cur | 0x1);
                    let _ = crate::trap::safe_mmio_read_u32(op.mmio_phys);
                }
            }
            op.applied = 1;
        }
        oi += 1;
    }

    // Stage 2: Ensure matching PCIe devices sit in D0 and have MSE + BME (+ IOSE) enabled.
    let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
    let seg_cnt = (prof.segment_count as usize).min(MAX_PCIE_SEGMENTS);
    let mut ni = 0usize;
    while ni < ncnt {
        let node = prof.nodes[ni];
        if node.present != 0 && (target_class == 0xFF || node.class_code == target_class) {
            let mut has_io = false;
            let mut has_mem = false;
            let bcnt = (node.bar_count as usize).min(MAX_MMIO_BARS);
            let mut bi = 0usize;
            while bi < bcnt {
                if node.bars[bi].active != 0 {
                    if node.bars[bi]._pad != 0 {
                        has_io = true;
                    } else if node.bars[bi].phys_addr != 0 {
                        has_mem = true;
                    }
                }
                bi += 1;
            }
            if has_io || has_mem {
                let mut si = 0usize;
                while si < seg_cnt {
                    let seg = prof.segments[si];
                    if seg.active != 0
                        && seg.ecam_base != 0
                        && seg.segment_group == node.segment_group
                        && node.bus >= seg.start_bus
                        && node.bus <= seg.end_bus
                    {
                        let bus_off = (node.bus.saturating_sub(seg.start_bus)) as u64;
                        if let Some(cfg) = seg
                            .ecam_base
                            .checked_add(bus_off << 20)
                            .and_then(|v| v.checked_add((node.device as u64) << 15))
                            .and_then(|v| v.checked_add((node.function as u64) << 12))
                        {
                            if is_valid_probe_phys_addr(cfg, 256, handoff, false) {
                                let hdr_type = ((unsafe { mmio_read_u32(cfg + 0x0C) } >> 16) & 0xFF) as u8;
                                let status_word = ((unsafe { mmio_read_u32(cfg + 0x04) } >> 16) & 0xFFFF) as u16;
                                let _ = unsafe { scan_pcie_caps(cfg, status_word) };
                                unsafe { enable_pci_command_bits(cfg, hdr_type, has_io, has_mem) };
                            }
                        }
                        break;
                    }
                    si += 1;
                }
                #[cfg(target_arch = "x86_64")]
                if seg_cnt == 0 && node.segment_group == 0 {
                    let cmd_status = unsafe { legacy_pci_cfg_read_u32(node.bus, node.device, node.function, 0x04) };
                    if cmd_status != 0xFFFF_FFFF {
                        let mut want = 0u32;
                        if has_io { want |= 0x0001; }
                        if has_mem { want |= 0x0002 | 0x0004; }
                        let new_cmd = (cmd_status & 0xFFFF) | want;
                        if new_cmd != (cmd_status & 0xFFFF) {
                            unsafe { legacy_pci_cfg_write_u32(node.bus, node.device, node.function, 0x04, new_cmd) };
                        }
                    }
                }
            }
        }
        ni += 1;
    }
}

/// Validates discovered MMIO and IO port resources against the firmware whitelist
/// before sealing the `LiveDeviceRegistry` read-only.
fn validate_resource_whitelist(bar: &DeviceBarResource, handoff: &BootHandoff) -> bool {
    if bar.active == 0 || bar.size == 0 {
        return false;
    }
    if bar.is_io != 0 {
        return bar.phys_addr >= 1 && bar.phys_addr.saturating_add(bar.size) <= 0x1_0000;
    }
    let end = match bar.phys_addr.checked_add(bar.size) {
        Some(e) if bar.phys_addr != 0 => e,
        _ => return false,
    };
    let fb = handoff.fb;
    if fb.phys_addr != 0 && fb.size_bytes != 0 {
        let fb_end = fb.phys_addr.saturating_add(fb.size_bytes);
        if bar.phys_addr >= fb.phys_addr && end <= fb_end {
            return true;
        }
    }
    // Reject MMIO windows sitting squarely inside conventional usable RAM (kind == 1).
    let mut i = 0usize;
    let cnt = handoff.region_count.min(handoff.regions.len());
    while i < cnt {
        let r = handoff.regions[i];
        if r.kind == 1 && r.length != 0 {
            let rend = r.base.saturating_add(r.length);
            if bar.phys_addr >= r.base && end <= rend {
                return false;
            }
        }
        i += 1;
    }
    true
}

/// Validates a `DeviceResource` against unaligned-safe `BootHandoff` memory regions (`addr_of!` + `read_unaligned`).
fn validate_resource_whitelist_raw(bar: &DeviceResource, handoff_ptr: *const BootHandoff) -> bool {
    if bar.active == 0 || bar.size == 0 {
        return false;
    }
    if bar.is_io != 0 {
        return bar.phys_addr >= 1 && bar.phys_addr.saturating_add(bar.size) <= 0x1_0000;
    }
    let end = match bar.phys_addr.checked_add(bar.size) {
        Some(e) if bar.phys_addr != 0 => e,
        _ => return false,
    };
    // SAFETY: Caller verified `handoff_ptr` non-null and >= 0x1000; reads use `addr_of!` + `read_unaligned`.
    let fb = unsafe { read_unaligned(addr_of!((*handoff_ptr).fb)) };
    if fb.phys_addr != 0 && fb.size_bytes != 0 {
        let fb_end = fb.phys_addr.saturating_add(fb.size_bytes);
        if bar.phys_addr >= fb.phys_addr && end <= fb_end {
            return true;
        }
    }
    // SAFETY: Reading `region_count` and `regions` elements unaligned from validated `handoff_ptr`.
    let cnt = unsafe { read_unaligned(addr_of!((*handoff_ptr).region_count)) }.min(MAX_MEM_REGIONS);
    let regions_base = unsafe { addr_of!((*handoff_ptr).regions) }.cast::<MemRegion>();
    let mut i = 0usize;
    while i < cnt {
        let r = unsafe { read_unaligned(regions_base.add(i)) };
        if r.kind == 1 && r.length != 0 {
            let rend = r.base.saturating_add(r.length);
            if bar.phys_addr >= r.base && end <= rend {
                return false;
            }
        }
        i += 1;
    }
    true
}

fn push_ascii(buf: &mut [u8], pos: &mut usize, s: &[u8]) {
    let mut i = 0usize;
    while i < s.len() && *pos < buf.len() {
        buf[*pos] = s[i];
        *pos += 1;
        i += 1;
    }
}

fn push_usize(buf: &mut [u8], pos: &mut usize, mut n: usize) {
    let mut digits = [0u8; 20];
    let mut dlen = 0usize;
    if n == 0 {
        digits[0] = b'0';
        dlen = 1;
    } else {
        while n > 0 && dlen < digits.len() {
            digits[dlen] = b'0' + (n % 10) as u8;
            n /= 10;
            dlen += 1;
        }
    }
    while dlen > 0 && *pos < buf.len() {
        dlen -= 1;
        buf[*pos] = digits[dlen];
        *pos += 1;
    }
}

fn push_hex(buf: &mut [u8], pos: &mut usize, mut n: usize) {
    let mut digits = [0u8; 16];
    let mut dlen = 0usize;
    if n == 0 {
        digits[0] = b'0';
        dlen = 1;
    } else {
        while n > 0 && dlen < digits.len() {
            let nib = (n & 0xF) as u8;
            digits[dlen] = if nib < 10 { b'0' + nib } else { b'a' + (nib - 10) };
            n >>= 4;
            dlen += 1;
        }
    }
    while dlen > 0 && *pos < buf.len() {
        dlen -= 1;
        buf[*pos] = digits[dlen];
        *pos += 1;
    }
}

/// Formats `[S4.0a3-loop] count=N handoff=0x...\r\n` into a stack buffer without heap allocation.
fn format_loop_diag_msg(buf: &mut [u8; 80], count: usize, handoff_addr: usize) -> &[u8] {
    let mut pos = 0usize;
    push_ascii(buf, &mut pos, b"[S4.0a3-loop] count=");
    push_usize(buf, &mut pos, count);
    push_ascii(buf, &mut pos, b" handoff=0x");
    push_hex(buf, &mut pos, handoff_addr);
    push_ascii(buf, &mut pos, b"\r\n");
    &buf[..pos]
}

/// Formats `[S4.0a4] Populated N devices\r\n` into a caller-supplied stack buffer without heap allocation.
fn format_populated_msg(buf: &mut [u8; 48], count: u32) -> &[u8] {
    let mut pos = 0usize;
    push_ascii(buf, &mut pos, b"[S4.0a4] Populated ");
    push_usize(buf, &mut pos, count as usize);
    push_ascii(buf, &mut pos, b" devices\r\n");
    &buf[..pos]
}

/// Formats `[S4.0a5] HMAC slice start=.. end=..\r\n` into a caller-supplied stack buffer.
fn format_hmac_slice_msg(buf: &mut [u8; 64], start_off: usize, end_off: usize) -> &[u8] {
    let mut pos = 0usize;
    push_ascii(buf, &mut pos, b"[S4.0a5] HMAC slice start=");
    push_usize(buf, &mut pos, start_off);
    push_ascii(buf, &mut pos, b" end=");
    push_usize(buf, &mut pos, end_off);
    push_ascii(buf, &mut pos, b"\r\n");
    &buf[..pos]
}

/// Computes a deterministic SHA-256 board signature using raw pointers and `read_unaligned`.
#[inline(never)]
fn compute_board_signature_raw(
    handoff_ptr: *const BootHandoff,
    prof_ptr: *const SavedHardwareProfile,
) -> [u8; 32] {
    // SAFETY: Caller verified `handoff_ptr` and `prof_ptr` non-null and >= 0x1000.
    let (prof_isa, smp_cnt, seg_cnt, ecam_base, intc_base, timer_base) = unsafe {
        (
            read_unaligned(addr_of!((*prof_ptr).isa)),
            read_unaligned(addr_of!((*prof_ptr).smp_cpu_count)),
            read_unaligned(addr_of!((*prof_ptr).segment_count)),
            read_unaligned(addr_of!((*prof_ptr).ecam_base)),
            read_unaligned(addr_of!((*prof_ptr).intc_base)),
            read_unaligned(addr_of!((*prof_ptr).timer_base)),
        )
    };
    let (serial_as, rsdp_phys, dtb_phys, fb, acpi_cnt) = unsafe {
        (
            read_unaligned(addr_of!((*handoff_ptr).serial_addr_space)),
            read_unaligned(addr_of!((*handoff_ptr).rsdp_phys)),
            read_unaligned(addr_of!((*handoff_ptr).dtb_phys)),
            read_unaligned(addr_of!((*handoff_ptr).fb)),
            read_unaligned(addr_of!((*handoff_ptr).acpi_table_count)),
        )
    };
    let mut buf = [0u8; 128];
    buf[0..4].copy_from_slice(&(prof_isa as u32).to_le_bytes());
    buf[4] = smp_cnt;
    buf[5] = 0;
    buf[6] = seg_cnt;
    buf[7] = serial_as;
    buf[8..16].copy_from_slice(&ecam_base.to_le_bytes());
    buf[16..24].copy_from_slice(&intc_base.to_le_bytes());
    buf[24..32].copy_from_slice(&timer_base.to_le_bytes());
    buf[32..40].copy_from_slice(&rsdp_phys.to_le_bytes());
    buf[40..48].copy_from_slice(&dtb_phys.to_le_bytes());
    buf[48..56].copy_from_slice(&fb.phys_addr.to_le_bytes());
    buf[56..60].copy_from_slice(&fb.width.to_le_bytes());
    buf[60..64].copy_from_slice(&fb.height.to_le_bytes());
    let mut off = 64usize;
    let tcnt = (acpi_cnt as usize).min(4).min(MAX_ACPI_TABLES);
    let tbl_base = unsafe { addr_of!((*handoff_ptr).acpi_tables) }.cast::<AcpiTableSummary>();
    let mut t = 0usize;
    while t < tcnt && off + 16 <= buf.len() {
        let tbl = unsafe { read_unaligned(tbl_base.add(t)) };
        buf[off..off + 4].copy_from_slice(&tbl.signature);
        buf[off + 4..off + 10].copy_from_slice(&tbl.oem_id);
        buf[off + 10..off + 14].copy_from_slice(&tbl.length.to_le_bytes());
        off += 16;
        t += 1;
    }
    sha256_digest(&buf)
}

/// Computes a deterministic SHA-256 board signature binding the saved profile to this machine.
#[inline(never)]
pub fn compute_board_signature(handoff: &BootHandoff, prof: &SavedHardwareProfile) -> [u8; 32] {
    compute_board_signature_raw(handoff as *const BootHandoff, prof as *const SavedHardwareProfile)
}

/// Counts valid discovered devices in `handoff` after checking base pointer and alignment.
pub fn count_discovered_devices(handoff: &BootHandoff) -> usize {
    let dev_ptr = handoff.devices.as_ptr();
    let dev_align = core::mem::align_of::<UniversalDevice>();
    if dev_ptr.is_null() || (dev_ptr as usize) < 0x1000 || (dev_ptr as usize) % dev_align != 0 {
        return 0;
    }
    (handoff.device_count as usize).min(MAX_UNIVERSAL_DEVICES)
}

/// Computes the HMAC-SHA256 integrity tag over the dynamic `LiveDeviceRegistry` payload (`total_bytes`).
fn compute_registry_hmac_logged<F: FnMut(&[u8])>(
    reg: &LiveDeviceRegistry,
    mut log: F,
) -> [u8; 32] {
    let base = (reg as *const LiveDeviceRegistry).cast::<u8>();
    if base.is_null()
        || (base as usize) < 0x1000
        || (base as usize) % core::mem::align_of::<LiveDeviceRegistry>() != 0
    {
        return [0u8; 32];
    }
    let total = reg.total_bytes as usize;
    let hdr_sz = core::mem::size_of::<LiveDeviceRegistry>();
    if total < 96 || total < hdr_sz {
        return [0u8; 32];
    }
    let Some(min_total) = LiveDeviceRegistry::total_bytes_for_capacity(reg.capacity as usize) else {
        return [0u8; 32];
    };
    if total < min_total {
        return [0u8; 32];
    }
    let start = (&reg.cpu_topology as *const CpuTopologySummary).cast::<u8>();
    let hdr_off = (start as usize).saturating_sub(base as usize);
    if hdr_off < 96 || hdr_off >= total {
        return [0u8; 32];
    }
    let len = total - hdr_off;
    let mut key = [0u8; 62];
    key[..32].copy_from_slice(&reg.board_signature);
    key[32..46].copy_from_slice(b"ABANTO-LDR2-V2");
    key[46..50].copy_from_slice(&reg.capacity.to_le_bytes());
    key[50..54].copy_from_slice(&reg.total_bytes.to_le_bytes());
    key[54..58].copy_from_slice(&reg.active_count.to_le_bytes());
    key[58..62].copy_from_slice(&reg.recovery_level.to_le_bytes());
    let mut msg_buf = [0u8; 64];
    log(format_hmac_slice_msg(&mut msg_buf, hdr_off, total));
    // SAFETY: Caller allocated `total_bytes >= size_of::<LiveDeviceRegistry>() + capacity * size_of::<UniversalDeviceSlot>()`
    // as contiguous aligned memory starting at `reg`; `hdr_off..total` (`>= 96`) covers `cpu_topology` through all dynamic slots.
    let body = unsafe { core::slice::from_raw_parts(start, len) };
    hmac_sha256(&key, body)
}

pub fn seal_live_registry_logged<F: FnMut(&[u8])>(reg: &mut LiveDeviceRegistry, mut log: F) {
    let base = (reg as *const LiveDeviceRegistry).cast::<u8>();
    if base.is_null()
        || (base as usize) < 0x1000
        || (base as usize) % core::mem::align_of::<LiveDeviceRegistry>() != 0
    {
        return;
    }
    let total = reg.total_bytes as usize;
    if total < 96 || total < core::mem::size_of::<LiveDeviceRegistry>() {
        reg.hmac_signature = [0u8; 32];
        return;
    }
    reg.magic = LIVE_REGISTRY_MAGIC;
    reg.version = LIVE_REGISTRY_VERSION;
    reg.hmac_signature = compute_registry_hmac_logged(reg, &mut log);
}

pub fn seal_live_registry(reg: &mut LiveDeviceRegistry) {
    seal_live_registry_logged(reg, |_| {});
}

pub fn verify_live_registry_hmac(reg: &LiveDeviceRegistry) -> bool {
    let base = (reg as *const LiveDeviceRegistry).cast::<u8>();
    if base.is_null()
        || (base as usize) < 0x1000
        || (base as usize) % core::mem::align_of::<LiveDeviceRegistry>() != 0
    {
        return false;
    }
    if (reg.total_bytes as usize) < 96 || !reg.is_valid_header() {
        return false;
    }
    let expected = compute_registry_hmac_logged(reg, |_| {});
    ct_eq_32(&expected, &reg.hmac_signature)
}

/// Populates the dynamically-allocated HAL `LiveDeviceRegistry` ("LDR2" v2) in-place without sealing HMAC,
/// accepting raw pointers and scalars to keep the entry stack frame minimal.
/// Never calls `probe_direct_ps2_i8042` and performs zero port I/O or MMIO accesses.
pub fn populate_live_registry_unsealed_logged<F: FnMut(&[u8])>(
    reg_ptr: *mut LiveDeviceRegistry,
    handoff_ptr: *const BootHandoff,
    prof_ptr: *const SavedHardwareProfile,
    boot_attempts: u32,
    last_probed_slot: u32,
    mut log: F,
) {
    log(b"[S4.0a3] Starting device copy loop\r\n");

    let reg_raw = reg_ptr.cast::<u8>();
    let handoff_raw = handoff_ptr.cast::<u8>();
    let prof_raw = prof_ptr.cast::<u8>();
    if reg_raw.is_null()
        || (reg_raw as usize) < 0x1000
        || (reg_raw as usize) % core::mem::align_of::<LiveDeviceRegistry>() != 0
        || handoff_raw.is_null()
        || (handoff_raw as usize) < 0x1000
        || prof_raw.is_null()
        || (prof_raw as usize) < 0x1000
    {
        return;
    }

    // SAFETY: `reg_ptr` is non-null, >= 0x1000, and aligned to `LiveDeviceRegistry`.
    let (cap, total_bytes, prev_gen) = unsafe {
        (
            (*reg_ptr).capacity,
            (*reg_ptr).total_bytes,
            (*reg_ptr).generation_seq.load(Ordering::Acquire),
        )
    };
    let Some(min_total) = LiveDeviceRegistry::total_bytes_for_capacity(cap as usize) else {
        return;
    };
    let hdr_sz = core::mem::size_of::<LiveDeviceRegistry>();
    if (total_bytes as usize) < hdr_sz || (total_bytes as usize) < min_total {
        return;
    }

    // Zero full dynamic registry (header + all `capacity` contiguous slots) in-place before writing fields.
    unsafe {
        write_bytes(reg_raw, 0, total_bytes as usize);
    }

    // Read SavedHardwareProfile fields strictly via `addr_of!` + `read_unaligned` (zero unaligned refs).
    let (prof_isa, prof_smp, prof_intc, prof_timer, prof_ecam, prof_crc32) = unsafe {
        (
            read_unaligned(addr_of!((*prof_ptr).isa)),
            read_unaligned(addr_of!((*prof_ptr).smp_cpu_count)),
            read_unaligned(addr_of!((*prof_ptr).intc_base)),
            read_unaligned(addr_of!((*prof_ptr).timer_base)),
            read_unaligned(addr_of!((*prof_ptr).ecam_base)),
            read_unaligned(addr_of!((*prof_ptr).crc32)),
        )
    };

    let recovery_level = match boot_attempts {
        0 => 0, // Stage 0: normal fast-boot verified profile
        1 => 1, // Stage 1: full dual-source rescan
        2 => 2, // Stage 2: quarantine last_probed_slot
        _ => 3, // Stage 3: safe-mode minimal boot
    };
    let gen_seq = prev_gen.wrapping_add(1).max(1);

    // SAFETY: `reg_ptr` is aligned, writable `EFI_LOADER_DATA`, exclusively owned by loader.
    let reg = unsafe { &mut *reg_ptr };
    reg.magic = LIVE_REGISTRY_MAGIC;
    reg.version = LIVE_REGISTRY_VERSION;
    reg.capacity = cap;
    reg.total_bytes = total_bytes;
    reg.active_count = 0;
    reg.boot_attempts = boot_attempts;
    reg.last_probed_slot = last_probed_slot;
    reg.recovery_level = recovery_level;
    reg.cpu_topology.isa_id = prof_isa as u32;
    reg.cpu_topology.logical_cores = prof_smp.max(1) as u16;
    reg.cpu_topology.package_count = 1;
    reg.cpu_topology.timer_freq_hz = 0;
    reg.cpu_topology.intc_base = prof_intc;
    reg.cpu_topology.timer_base = prof_timer;
    reg.cpu_topology.ecam_base = prof_ecam;
    reg.cpu_topology.features = 0;
    log(b"[S4.0a3-1] zeroed & header ready\r\n");

    log(b"[S4.0a3-2] computing board_signature\r\n");
    let board_sig = compute_board_signature_raw(handoff_ptr, prof_ptr);
    reg.board_signature = board_sig;
    reg.generation_seq.store(gen_seq, Ordering::Release);
    log(b"[S4.0a3-3] board_signature ok\r\n");

    // Read `device_count` and device array pointer strictly via `addr_of!` + `read_unaligned`.
    let raw_dev_cnt = unsafe { read_unaligned(addr_of!((*handoff_ptr).device_count)) } as usize;
    let dev_base = unsafe { addr_of!((*handoff_ptr).devices) }.cast::<UniversalDevice>();
    let copy_cnt = if dev_base.is_null() || (dev_base as usize) < 0x1000 {
        0
    } else {
        raw_dev_cnt.min(MAX_UNIVERSAL_DEVICES).min(cap as usize)
    };

    // Compute slot base pointer directly rather than via `slots_mut_slice()`.
    let slot_sz = core::mem::size_of::<UniversalDeviceSlot>();
    let Some(slots_bytes) = copy_cnt.checked_mul(slot_sz) else {
        return;
    };
    if hdr_sz.saturating_add(slots_bytes) > total_bytes as usize {
        return;
    }
    let dst_slot_ptr = unsafe { reg_raw.add(hdr_sz) }.cast::<UniversalDeviceSlot>();
    if dst_slot_ptr.is_null()
        || (dst_slot_ptr as usize) < 0x1000
        || (dst_slot_ptr as usize) % core::mem::align_of::<UniversalDeviceSlot>() != 0
    {
        return;
    }

    {
        let mut diag_buf = [0u8; 80];
        log(format_loop_diag_msg(&mut diag_buf, copy_cnt, handoff_raw as usize));
    }

    let mut active = 0u32;
    let mut idx = 0usize;
    while idx < copy_cnt {
        // SAFETY: `idx < copy_cnt <= MAX_UNIVERSAL_DEVICES` and `read_unaligned` handles any `BootHandoff` alignment.
        let ud: UniversalDevice = unsafe { read_unaligned(dev_base.add(idx)) };
        // SAFETY: `dst_slot_ptr` is aligned and within `total_bytes`; `idx < copy_cnt <= cap`.
        let slot = unsafe { &mut *dst_slot_ptr.add(idx) };
        slot.bus_source = match ud.bus_type {
            BusType::Unknown => DiscoveryBusSource::Unknown,
            BusType::PCIe => DiscoveryBusSource::Pcie,
            BusType::AcpiDevice => DiscoveryBusSource::AcpiAml,
            BusType::DTBPlatform => DiscoveryBusSource::DtbFdt,
            BusType::LegacyIsa => DiscoveryBusSource::DirectPort,
            BusType::CustomMmio => DiscoveryBusSource::CustomMmio,
        };
        slot.class_code = ud.class_code;
        slot.subclass = ud.subclass;
        slot.prog_if = ud.prog_if;
        slot.vendor_id = ud.vendor_id;
        slot.device_id = ud.device_id;
        slot.irq_line = ud.irq_line;
        slot.gsi = ud.irq_line;
        slot.segment_group = ud.segment_group;
        slot.bus = ud.bus;
        slot.device = ud.device;
        slot.function = ud.function;
        slot.raw_identifier = ud.raw_identifier;
        if ud.bus_type == BusType::AcpiDevice || ud.bus_type == BusType::DTBPlatform {
            slot.i2c_slave_addr = ud.subsystem_id;
            if ud.bus_type == BusType::DTBPlatform {
                slot.hid_descr_addr = ud.subsystem_vendor_id;
            }
        }
        if ud.class_code == 0x09 && ud.subclass == 0x04 {
            slot.hid_protocol = ud.prog_if;
        }

        let mut b_out = 0u8;
        let b_in = (ud.bar_count as usize).min(6).min(MAX_MMIO_BARS);
        let mut b = 0usize;
        while b < b_in {
            let src_b = &ud.bars[b];
            if validate_resource_whitelist_raw(src_b, handoff_ptr) {
                let dst_b = &mut slot.bars[b_out as usize];
                dst_b.phys_addr = src_b.phys_addr;
                dst_b.size = src_b.size;
                dst_b.flags = src_b.flags;
                dst_b.is_io = src_b.is_io;
                dst_b.is_64bit = src_b.is_64bit;
                dst_b.is_prefetchable = src_b.is_prefetchable;
                dst_b.active = src_b.active;
                b_out += 1;
            }
            b += 1;
        }
        slot.bar_count = b_out;

        let is_essential = ud.class_code == 0x03
            || ud.class_code == 0x07
            || ud.class_code == 0x01
            || (ud.class_code == 0x09 && ud.bus_type == BusType::LegacyIsa);
        let quarantined = (recovery_level == 2 && (idx as u32) == last_probed_slot)
            || (recovery_level >= 3 && !is_essential);

        if quarantined {
            slot.lifecycle = DeviceLifecycleState::Quarantined;
            slot.capability_token = 0;
        } else {
            slot.lifecycle = DeviceLifecycleState::Discovered;
            slot.slot_generation = gen_seq as u32;
            slot.nonce = prof_crc32 ^ ((idx as u32).wrapping_mul(0x9E37_79B9) ^ 0xA920_2701);
            // Mint non-zero unique capability token bound to generation, slot index, class, and nonce.
            slot.capability_token = ((gen_seq & 0xFFFF) << 48)
                | (((ud.class_code as u64) & 0xFF) << 40)
                | (((idx as u64) & 0xFF) << 32)
                | (slot.nonce as u64);
            active = active.saturating_add(1);
        }
        idx += 1;
    }

    reg.active_count = active;
    let mut msg_buf = [0u8; 48];
    log(format_populated_msg(&mut msg_buf, active));
}

/// Populates the HAL `LiveDeviceRegistry` ("LDR2" v2) in-place without sealing HMAC.
/// Callers must invoke `seal_live_registry(reg)` afterwards before exposing the registry.
pub fn populate_live_registry_unsealed(
    reg: &mut LiveDeviceRegistry,
    handoff: &BootHandoff,
    prof: &SavedHardwareProfile,
    boot_attempts: u32,
    last_probed_slot: u32,
) {
    populate_live_registry_unsealed_logged(
        reg as *mut LiveDeviceRegistry,
        handoff as *const BootHandoff,
        prof as *const SavedHardwareProfile,
        boot_attempts,
        last_probed_slot,
        |_| {},
    );
}

/// Populates the HAL `LiveDeviceRegistry` ("LDR2" v2) with dynamic capability minting,
/// resource whitelist validation, 3-stage Boot Watchdog Auto-Recovery, and HMAC-SHA256 seal.
pub fn populate_live_registry(
    reg: &mut LiveDeviceRegistry,
    handoff: &BootHandoff,
    prof: &SavedHardwareProfile,
    boot_attempts: u32,
    last_probed_slot: u32,
) {
    populate_live_registry_unsealed(reg, handoff, prof, boot_attempts, last_probed_slot);
    seal_live_registry(reg);
}

/// Emits a zero-hardcoded-address message to dynamically discovered ACPI SPCR / DTB UART.
pub fn emit_dynamic_serial(addr_space: u8, base: u64, msg: &[u8]) {
    if addr_space == 0 || base < 0x1000 && addr_space == 1 || base == 0 {
        return;
    }
    if addr_space == 1 {
        for &b in msg {
            let _ = crate::trap::safe_mmio_write_u8(base, b);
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
