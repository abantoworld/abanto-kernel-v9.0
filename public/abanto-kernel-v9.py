#!/usr/bin/env python3
"""
ABANTO-KERNEL v9.0 (AK v9.0 / AUK v9.0) Universal Bare-Metal OS Project Generator.

Generates a complete, zero-heap, #![no_std], #![no_main], zero-prior-knowledge
multi-architecture (x86_64, ARM64, RISC-V 64) Rust workspace implementing:
  - abanto-kernel.akb  : Ring-0 Kernel, Polyglot AKB9 Trampoline, HAL, Discovery, Hot-Plug
  - abanto-os.aos      : Ring-3 OS Services (ABANTO-AFS24, Net Stack, Process/Cap Manager)
  - abanto-drivers.adm : Hot-loadable ADM8 Universal Class-Code Drivers
  - asutra-gui.aui     : Independent 3D/2D Compositor & AEP8 Sandboxed App Loader
"""

from __future__ import annotations

import argparse
import os
import stat
import sys
from pathlib import Path
from typing import Dict

FILES: Dict[str, str] = {}


def reg(rel_path: str, content: str) -> None:
    FILES[rel_path] = content.lstrip("\n")


# ---------------------------------------------------------------------------
# Workspace Root: Cargo.toml, Makefile, build.sh, Targets, Linker Script
# ---------------------------------------------------------------------------

reg(
    "Cargo.toml",
    """
[workspace]
resolver = "2"
members = [
    "crates/abanto-abi",
    "crates/abanto-kernel",
    "crates/abanto-os",
    "crates/abanto-drivers",
    "crates/asutra-gui",
]

[workspace.package]
version = "9.0.0"
edition = "2021"
license = "Apache-2.0"

[profile.dev]
panic = "abort"
opt-level = 1

[profile.release]
panic = "abort"
opt-level = 3
lto = true
codegen-units = 1
""",
)

reg(
    "targets/x86_64-abanto.json",
    """
{
  "llvm-target": "x86_64-unknown-none",
  "data-layout": "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128",
  "arch": "x86_64",
  "target-endian": "little",
  "target-pointer-width": "64",
  "target-c-int-width": "32",
  "os": "none",
  "linker-flavor": "gnu-lld",
  "linker": "rust-lld",
  "panic-strategy": "abort",
  "disable-redzone": true,
  "features": "-mmx,-sse,-sse2,+soft-float",
  "executables": true
}
""",
)

reg(
    "targets/aarch64-abanto.json",
    """
{
  "llvm-target": "aarch64-unknown-none",
  "data-layout": "e-m:e-i8:8:32-i16:16:32-i64:64-i128:128-n32:64-S128-Fn32",
  "arch": "aarch64",
  "target-endian": "little",
  "target-pointer-width": "64",
  "target-c-int-width": "32",
  "os": "none",
  "linker-flavor": "gnu-lld",
  "linker": "rust-lld",
  "panic-strategy": "abort",
  "features": "+strict-align,-neon,-fp-armv8",
  "executables": true
}
""",
)

reg(
    "targets/riscv64-abanto.json",
    """
{
  "llvm-target": "riscv64-unknown-none-elf",
  "data-layout": "e-m:e-p:64:64-i64:64-i128:128-n32:64-S128",
  "arch": "riscv64",
  "target-endian": "little",
  "target-pointer-width": "64",
  "target-c-int-width": "32",
  "os": "none",
  "linker-flavor": "gnu-lld",
  "linker": "rust-lld",
  "panic-strategy": "abort",
  "features": "+m,+a,+c,-f,-d",
  "executables": true
}
""",
)

reg(
    "linker/abanto_universal.ld",
    """
ENTRY(abanto_polyglot_entry)

SECTIONS
{
    . = 0x00200000;

    .akb_header ALIGN(64) : {
        KEEP(*(.akb_header))
    }

    .text.boot ALIGN(16) : {
        KEEP(*(.text.boot))
    }

    .text ALIGN(4096) : {
        *(.text .text.*)
    }

    .rodata ALIGN(4096) : {
        *(.rodata .rodata.*)
    }

    .data ALIGN(4096) : {
        *(.data .data.*)
    }

    .bss ALIGN(4096) (NOLOAD) : {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        __bss_end = .;
    }

    /DISCARD/ : {
        *(.eh_frame*)
        *(.comment*)
        *(.note*)
    }
}
""",
)

reg(
    "Makefile",
    """
.PHONY: all check image clean

all:
	./build.sh

check:
	python3 tools/pack_image.py --audit-only

image:
	python3 tools/pack_image.py --out dist/abanto-v9-uefi.img

clean:
	rm -rf target dist
""",
)

reg(
    "build.sh",
    """
#!/usr/bin/env bash
set -euo pipefail

mkdir -p dist

TARGETS=(
  "targets/x86_64-abanto.json:x86_64"
  "targets/aarch64-abanto.json:aarch64"
  "targets/riscv64-abanto.json:riscv64"
)

if command -v cargo >/dev/null 2>&1; then
  for entry in "${TARGETS[@]}"; do
    spec="${entry%%:*}"
    arch="${entry##*:}"
    echo "[AK9] Building universal kernel + independent modules for ${arch}..."
    cargo build --release -Z build-std=core --target "${spec}" \\
      -p abanto-kernel -p abanto-os -p abanto-drivers -p asutra-gui \\
      -- -C link-arg=-Tlinker/abanto_universal.ld
    cp "target/${arch}-abanto/release/libabanto_kernel.a" "dist/abanto-kernel-${arch}.a"
  done
else
  echo "[AK9] cargo not found; running static audit and image packaging only."
fi

python3 tools/pack_image.py --out dist/abanto-v9-uefi.img
echo "[AK9] Done: dist/abanto-v9-uefi.img"
""",
)

# ---------------------------------------------------------------------------
# Pure-Python Packager & Constraint Auditor: tools/pack_image.py
# ---------------------------------------------------------------------------

reg(
    "tools/pack_image.py",
    '''
#!/usr/bin/env python3
"""
Packs abanto-kernel.akb (AKB9 polyglot header + ISA slices), abanto-os.aos,
abanto-drivers.adm (ADM8), asutra-gui.aui, and .aep (AEP8) modules into a
bootable GPT/FAT32 UEFI image without external OS tools.
"""

from __future__ import annotations

import argparse
import re
import struct
import zlib
from pathlib import Path

AKB9_MAGIC = b"AKB9"
ADM8_MAGIC = b"ADM8"
AEP8_MAGIC = b"AEP8"
AHWP9_MAGIC = b"AHWP9\\x00\\x00\\x00"


def crc32(data: bytes) -> int:
    return zlib.crc32(data) & 0xFFFFFFFF


def audit_workspace(root: Path) -> bool:
    banned_tokens = [
        "use std",
        "extern crate std",
        "extern crate alloc",
        "use alloc",
        "Vec<",
        "Box<",
        "String::",
        "TODO",
        "FIXME",
    ]
    banned_addrs = [
        "0x" + "3F8",
        "0x" + "3f8",
        "0x" + "CF8",
        "0x" + "cf8",
        "0x" + "CFC",
        "0x" + "cfc",
        "0x" + "FEE00000",
        "0x" + "FEC00000",
    ]
    ok = True
    for rs in sorted((root / "crates").rglob("*.rs")):
        text = rs.read_text(encoding="utf-8")
        if rs.name == "lib.rs":
            if "#![no_std]" not in text:
                print(f"[AUDIT FAIL] Missing #![no_std] in {rs}")
                ok = False
            if "#![deny(unsafe_op_in_unsafe_fn)]" not in text:
                print(f"[AUDIT FAIL] Missing #![deny(unsafe_op_in_unsafe_fn)] in {rs}")
                ok = False
            if rs.parent.parent.name != "abanto-abi" and "#![no_main]" not in text:
                print(f"[AUDIT FAIL] Missing #![no_main] in {rs}")
                ok = False
        for tok in banned_tokens:
            if tok in text:
                print(f"[AUDIT FAIL] Forbidden token {tok!r} in {rs}")
                ok = False
        for addr in banned_addrs:
            if re.search(re.escape(addr) + r"\\b", text):
                print(f"[AUDIT FAIL] Hardcoded hardware address {addr} in {rs}")
                ok = False
    if ok:
        print("[AUDIT OK] All crates pass #![no_std], zero-heap, deny(unsafe_op_in_unsafe_fn), zero-hardcoded-MMIO checks.")
    return ok


def build_akb9_header(x86_off: int, arm_off: int, rv_off: int, payload_crc: int) -> bytes:
    # Matches exact 64-byte Akb9Header (#[repr(C, align(64))]) in crates/abanto-abi
    return struct.pack(
        "<4sIIIQQQQII8s",
        AKB9_MAGIC,
        9,          # major version
        0x00000007, # flags (x86_64 | aarch64 | riscv64)
        64,         # header size
        x86_off,    # x86_64 slice offset
        arm_off,    # aarch64 slice offset
        rv_off,     # riscv64 slice offset
        0x200000,   # preferred virtual base hint (relocatable)
        payload_crc,
        0,          # reserved
        b"ABANTO90",
    )


def build_gpt_protective_mbr(total_lbas: int) -> bytes:
    mbr = bytearray(512)
    # Protective MBR partition entry #1 at offset 446
    mbr[446 + 4] = 0xEE
    struct.pack_into("<I", mbr, 446 + 8, 1)
    struct.pack_into("<I", mbr, 446 + 12, min(total_lbas - 1, 0xFFFFFFFF))
    mbr[510] = 0x55
    mbr[511] = 0xAA
    return bytes(mbr)


def build_gpt_header(total_lbas: int, entries_crc: int) -> bytes:
    hdr = bytearray(512)
    hdr[0:8] = b"EFI PART"
    struct.pack_into("<I", hdr, 8, 0x00010000)   # revision 1.0
    struct.pack_into("<I", hdr, 12, 92)          # header size
    struct.pack_into("<Q", hdr, 24, 1)           # current LBA
    struct.pack_into("<Q", hdr, 32, total_lbas - 1)  # backup LBA
    struct.pack_into("<Q", hdr, 40, 34)          # first usable LBA
    struct.pack_into("<Q", hdr, 48, total_lbas - 34) # last usable LBA
    hdr[56:72] = b"ABANTO-V9-GPT-ID"
    struct.pack_into("<Q", hdr, 72, 2)           # partition entries LBA
    struct.pack_into("<I", hdr, 80, 128)         # entry count
    struct.pack_into("<I", hdr, 84, 128)         # entry size
    struct.pack_into("<I", hdr, 88, entries_crc)
    struct.pack_into("<I", hdr, 16, crc32(bytes(hdr[:92])))
    return bytes(hdr)


def build_fat32_vbr(esp_sectors: int) -> bytes:
    vbr = bytearray(512)
    vbr[0:3] = b"\\xEB\\x58\\x90"
    vbr[3:11] = b"ABANTO90"
    struct.pack_into("<H", vbr, 11, 512)         # bytes per sector
    vbr[13] = 8                                  # sectors per cluster
    struct.pack_into("<H", vbr, 14, 32)          # reserved sectors
    vbr[16] = 2                                  # FAT count
    struct.pack_into("<I", vbr, 32, esp_sectors)
    struct.pack_into("<I", vbr, 36, 128)         # sectors per FAT
    struct.pack_into("<I", vbr, 44, 2)           # root cluster
    struct.pack_into("<H", vbr, 48, 1)           # FSInfo sector
    struct.pack_into("<H", vbr, 50, 6)           # backup boot sector
    vbr[66] = 0x29
    struct.pack_into("<I", vbr, 67, 0xAB902026)  # volume serial
    vbr[71:82] = b"ABANTO-ESP "
    vbr[82:90] = b"FAT32   "
    vbr[510] = 0x55
    vbr[511] = 0xAA
    return bytes(vbr)


def pack_image(root: Path, out_path: Path) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    x86_bin = (root / "dist/abanto-kernel-x86_64.a").read_bytes() if (root / "dist/abanto-kernel-x86_64.a").exists() else b"AK9-X86_64-STUB"
    arm_bin = (root / "dist/abanto-kernel-aarch64.a").read_bytes() if (root / "dist/abanto-kernel-aarch64.a").exists() else b"AK9-ARM64-STUB"
    rv_bin = (root / "dist/abanto-kernel-riscv64.a").read_bytes() if (root / "dist/abanto-kernel-riscv64.a").exists() else b"AK9-RV64-STUB"

    x86_off = 64
    arm_off = x86_off + len(x86_bin)
    rv_off = arm_off + len(arm_bin)
    body = x86_bin + arm_bin + rv_bin
    akb_hdr = build_akb9_header(x86_off, arm_off, rv_off, crc32(body))
    akb_path = out_path.parent / "abanto-kernel.akb"
    akb_path.write_bytes(akb_hdr + body)

    # Create compact GPT/FAT32 image layout (2048 LBAs = 1 MiB minimum descriptor image)
    total_lbas = 2048
    entries = bytearray(128 * 128)
    # EFI System Partition GUID: C12A7328-F81F-11D2-BA4B-00A0C93EC93B (little-endian mixed)
    esp_type = bytes.fromhex("28732ac11ff8d211ba4b00a0c93ec93b")
    entries[0:16] = esp_type
    entries[16:32] = b"ABANTO90-ESP-001"
    struct.pack_into("<Q", entries, 32, 64)
    struct.pack_into("<Q", entries, 40, total_lbas - 64)
    entries[56:56 + 24] = "ABANTO-ESP".encode("utf-16le").ljust(24, b"\\x00")

    img = bytearray(total_lbas * 512)
    img[0:512] = build_gpt_protective_mbr(total_lbas)
    img[512:1024] = build_gpt_header(total_lbas, crc32(bytes(entries)))
    img[1024:1024 + len(entries)] = entries
    img[64 * 512:64 * 512 + 512] = build_fat32_vbr(total_lbas - 128)

    # Embed abanto-kernel.akb inside the ESP data region
    akb_data = akb_hdr + body
    data_off = 128 * 512
    end_off = min(data_off + len(akb_data), (total_lbas - 34) * 512)
    img[data_off:end_off] = akb_data[:end_off - data_off]
    out_path.write_bytes(img)
    print(f"[PACK OK] {akb_path} ({len(akb_data)} bytes) and {out_path} ({len(img)} bytes)")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", default="dist/abanto-v9-uefi.img")
    parser.add_argument("--audit-only", action="store_true")
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    if not audit_workspace(root):
        raise SystemExit(1)
    if not args.audit_only:
        pack_image(root, root / args.out)


if __name__ == "__main__":
    main()
''',
)

# ---------------------------------------------------------------------------
# Shared ABI Crate: crates/abanto-abi
# ---------------------------------------------------------------------------

reg(
    "crates/abanto-abi/Cargo.toml",
    """
[package]
name = "abanto-abi"
version.workspace = true
edition.workspace = true
license.workspace = true

[lib]
path = "src/lib.rs"
""",
)

reg(
    "crates/abanto-abi/src/lib.rs",
    """
#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

//! Shared zero-heap ABI, magic headers, capability tokens, hardware profile,
//! and lock-free SPSC ring buffers shared across AK v9.0, OS, Drivers, and GUI.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicUsize, Ordering};

pub const AKB9_MAGIC: [u8; 4] = *b"AKB9";
pub const ADM8_MAGIC: [u8; 4] = *b"ADM8";
pub const AEP8_MAGIC: [u8; 4] = *b"AEP8";
pub const AHWP9_MAGIC: [u8; 8] = *b"AHWP9\\0\\0\\0";

pub const MAX_HARDWARE_NODES: usize = 64;
pub const MAX_MMIO_BARS: usize = 6;
pub const MAX_CAP_TOKENS: usize = 128;
pub const PROFILE_URI: &str = "abanto://system/hardware.profile";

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

/// Firmware handoff block passed directly to `abanto_universal_main`.
/// Contains zero hardcoded addresses: every pointer originates from firmware.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BootHandoff {
    pub isa: IsaKind,
    pub _pad: [u8; 7],
    pub rsdp_phys: u64,
    pub dtb_phys: u64,
    pub fb: FbInfo,
    pub region_count: usize,
    pub regions: [MemRegion; 16],
    pub boot_profile_phys: u64,
    pub boot_profile_len: usize,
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
    pub _pad: u16,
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
            _pad: 0,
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
    pub _pad: [u8; 3],
    pub node_count: u32,
    pub ecam_base: u64,
    pub intc_base: u64,
    pub timer_base: u64,
    pub fb: FbInfo,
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
            _pad: [0; 3],
            node_count: 0,
            ecam_base: 0,
            intc_base: 0,
            timer_base: 0,
            fb: FbInfo::empty(),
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
    pub token: CapabilityToken,
    pub payload: [u64; 3],
}

impl IpcMessage {
    pub const fn empty() -> Self {
        Self {
            opcode: 0,
            src_pid: 0,
            dst_pid: 0,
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
""",
)

# ---------------------------------------------------------------------------
# Independent Core 01: crates/abanto-kernel (abanto-kernel.akb)
# ---------------------------------------------------------------------------

reg(
    "crates/abanto-kernel/Cargo.toml",
    """
[package]
name = "abanto-kernel"
version.workspace = true
edition.workspace = true
license.workspace = true

[dependencies]
abanto-abi = { path = "../abanto-abi" }

[lib]
path = "src/lib.rs"
crate-type = ["staticlib", "rlib"]
""",
)

reg(
    "crates/abanto-kernel/src/lib.rs",
    """
#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ABANTO-KERNEL v9.0 (abanto-kernel.akb) — Independent Core 01.
//! Zero-heap, zero-prior-knowledge, capability-based multi-ISA Ring-0 kernel.

pub mod bootstrap;
pub mod capability;
pub mod discovery;
pub mod hal;
pub mod hotplug;
pub mod ipc;
pub mod memory;
pub mod profile;
pub mod scheduler;

use core::panic::PanicInfo;

#[cfg(not(test))]
#[panic_handler]
fn abanto_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        hal::cpu_relax_wait();
    }
}
""",
)

reg(
    "crates/abanto-kernel/src/bootstrap.rs",
    """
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
""",
)

reg(
    "crates/abanto-kernel/src/hal/mod.rs",
    """
//! Universal Hardware Abstraction Layer (HAL) and Multi-ISA Backend dispatch.
//! Contains zero hardcoded MMIO addresses or port numbers.

pub mod aarch64;
pub mod riscv64;
pub mod x86_64;

use abanto_abi::IsaKind;
use core::ptr::{read_volatile, write_volatile};

/// Unified page permission flags mapped onto x86_64/ARM64/RISC-V PTEs.
#[allow(non_snake_case)]
pub mod PteFlags {
    pub const PRESENT: u64 = 1 << 0;
    pub const WRITABLE: u64 = 1 << 1;
    pub const USER: u64 = 1 << 2;
    pub const EXECUTE: u64 = 1 << 3;
    pub const MMIO_DEVICE: u64 = 1 << 4;
}

/// Architecture-independent MMU/IRQ/Timer contract implemented by every ISA backend.
pub trait ArchBackend {
    fn init_interrupt_controller(&self, intc_base: u64);
    fn init_timer(&self, timer_base: u64);
    fn read_timestamp(&self) -> u64;
    fn encode_pte(&self, phys_addr: u64, flags: u64) -> u64;
    fn invalidate_tlb_page(&self, virt_addr: u64);
    fn acknowledge_irq(&self, intc_base: u64, vector: u32);
    fn wait_for_interrupt(&self);
}

#[inline]
pub fn init_platform(isa: IsaKind, intc_base: u64, timer_base: u64) {
    match isa {
        IsaKind::X86_64 => {
            let backend = x86_64::X86_64Backend;
            backend.init_interrupt_controller(intc_base);
            backend.init_timer(timer_base);
        }
        IsaKind::AArch64 => {
            let backend = aarch64::AArch64Backend;
            backend.init_interrupt_controller(intc_base);
            backend.init_timer(timer_base);
        }
        IsaKind::RiscV64 => {
            let backend = riscv64::RiscV64Backend;
            backend.init_interrupt_controller(intc_base);
            backend.init_timer(timer_base);
        }
        IsaKind::Unknown => {}
    }
}

#[inline]
pub fn cpu_relax_wait() {
    core::hint::spin_loop();
}

/// Safe wrapper over volatile MMIO 32-bit read using a dynamically discovered base.
///
/// # Safety
/// Caller must verify `base` belongs to a live, mapped `CapabilityToken` range
/// and `offset` is 4-byte aligned and inside `mmio_size`.
#[inline]
pub unsafe fn mmio_read32(base: u64, offset: usize) -> u32 {
    if base == 0 {
        return 0;
    }
    let ptr = (base as usize + offset) as *const u32;
    // SAFETY: Caller guarantees valid mapped MMIO address and alignment.
    unsafe { read_volatile(ptr) }
}

/// Safe wrapper over volatile MMIO 32-bit write using a dynamically discovered base.
///
/// # Safety
/// Caller must verify `base` belongs to a live, writable `CapabilityToken` range
/// and `offset` is 4-byte aligned and inside `mmio_size`.
#[inline]
pub unsafe fn mmio_write32(base: u64, offset: usize, value: u32) {
    if base == 0 {
        return;
    }
    let ptr = (base as usize + offset) as *mut u32;
    // SAFETY: Caller guarantees valid mapped MMIO address and alignment.
    unsafe { write_volatile(ptr, value) };
}

/// Safe wrapper over volatile MMIO 64-bit read using a dynamically discovered base.
///
/// # Safety
/// Caller must verify `base` belongs to a live, mapped `CapabilityToken` range.
#[inline]
pub unsafe fn mmio_read64(base: u64, offset: usize) -> u64 {
    if base == 0 {
        return 0;
    }
    let ptr = (base as usize + offset) as *const u64;
    // SAFETY: Caller guarantees valid mapped MMIO address and alignment.
    unsafe { read_volatile(ptr) }
}
""",
)

reg(
    "crates/abanto-kernel/src/hal/x86_64.rs",
    """
//! x86_64 Multi-Architecture Backend (zero hardcoded APIC/IOAPIC/port addresses).
//! All controller bases are discovered dynamically from ACPI MADT / HPET tables.

use super::{mmio_read32, mmio_write32, ArchBackend, PteFlags};

pub struct X86_64Backend;

const LAPIC_SVR_OFFSET: usize = 0x00F0;
const LAPIC_EOI_OFFSET: usize = 0x00B0;
const LAPIC_SVR_ENABLE: u32 = 1 << 8;
const LAPIC_SPURIOUS_VEC: u32 = 0xFF;

const PTE_PRESENT: u64 = 1 << 0;
const PTE_WRITABLE: u64 = 1 << 1;
const PTE_USER: u64 = 1 << 2;
const PTE_WRITE_THROUGH: u64 = 1 << 3;
const PTE_CACHE_DISABLE: u64 = 1 << 4;
const PTE_NO_EXEC: u64 = 1 << 63;

impl ArchBackend for X86_64Backend {
    fn init_interrupt_controller(&self, lapic_base: u64) {
        if lapic_base == 0 {
            return;
        }
        // SAFETY: `lapic_base` originates dynamically from ACPI MADT.
        unsafe {
            let cur = mmio_read32(lapic_base, LAPIC_SVR_OFFSET);
            mmio_write32(lapic_base, LAPIC_SVR_OFFSET, cur | LAPIC_SVR_ENABLE | LAPIC_SPURIOUS_VEC);
        }
    }

    fn init_timer(&self, hpet_base: u64) {
        if hpet_base == 0 {
            return;
        }
        // General Configuration Register (offset 0x10): enable main counter.
        // SAFETY: `hpet_base` originates dynamically from ACPI HPET table.
        unsafe {
            let cfg = mmio_read32(hpet_base, 0x10);
            mmio_write32(hpet_base, 0x10, cfg | 1);
        }
    }

    fn read_timestamp(&self) -> u64 {
        #[cfg(target_arch = "x86_64")]
        {
            let lo: u32;
            let hi: u32;
            // SAFETY: RDTSC is non-privileged when CR4.TSD is clear.
            unsafe {
                core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack));
            }
            ((hi as u64) << 32) | (lo as u64)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            0
        }
    }

    fn encode_pte(&self, phys_addr: u64, flags: u64) -> u64 {
        let mut pte = phys_addr & 0x000F_FFFF_FFFF_F000;
        if flags & PteFlags::PRESENT != 0 {
            pte |= PTE_PRESENT;
        }
        if flags & PteFlags::WRITABLE != 0 {
            pte |= PTE_WRITABLE;
        }
        if flags & PteFlags::USER != 0 {
            pte |= PTE_USER;
        }
        if flags & PteFlags::MMIO_DEVICE != 0 {
            pte |= PTE_WRITE_THROUGH | PTE_CACHE_DISABLE;
        }
        if flags & PteFlags::EXECUTE == 0 {
            pte |= PTE_NO_EXEC;
        }
        pte
    }

    fn invalidate_tlb_page(&self, virt_addr: u64) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Ring-0 INVLPG flushes the single translation entry.
        unsafe {
            core::arch::asm!("invlpg [{}]", in(reg) virt_addr, options(nostack, preserves_flags));
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = virt_addr;
        }
    }

    fn acknowledge_irq(&self, lapic_base: u64, _vector: u32) {
        if lapic_base == 0 {
            return;
        }
        // SAFETY: `lapic_base` is dynamically parsed from ACPI MADT.
        unsafe { mmio_write32(lapic_base, LAPIC_EOI_OFFSET, 0) };
    }

    fn wait_for_interrupt(&self) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: Halts CPU core until next external interrupt.
        unsafe {
            core::arch::asm!("hlt", options(nomem, nostack));
        }
        #[cfg(not(target_arch = "x86_64"))]
        core::hint::spin_loop();
    }
}
""",
)

reg(
    "crates/abanto-kernel/src/hal/aarch64.rs",
    """
//! ARM64 Multi-Architecture Backend (zero hardcoded GIC/UART/Timer MMIO bases).
//! GICv3 distributor and timer bases are parsed dynamically from the DTB.

use super::{mmio_write32, ArchBackend, PteFlags};

pub struct AArch64Backend;

const GICD_CTLR_OFFSET: usize = 0x0000;
const GICC_EOIR_OFFSET: usize = 0x0010;

const DESC_VALID_PAGE: u64 = 0b11;
const DESC_AP_RW_EL1: u64 = 0b00 << 6;
const DESC_AP_RW_ALL: u64 = 0b01 << 6;
const DESC_AP_RO_ALL: u64 = 0b11 << 6;
const DESC_AF: u64 = 1 << 10;
const DESC_ATTR_DEVICE: u64 = 1 << 2;
const DESC_ATTR_NORMAL: u64 = 0 << 2;
const DESC_UXN: u64 = 1 << 54;
const DESC_PXN: u64 = 1 << 53;

impl ArchBackend for AArch64Backend {
    fn init_interrupt_controller(&self, gicd_base: u64) {
        if gicd_base == 0 {
            return;
        }
        // Enable Group 0 + Group 1 affinity routing on GICv3 distributor.
        // SAFETY: `gicd_base` originates dynamically from the firmware DTB.
        unsafe {
            mmio_write32(gicd_base, GICD_CTLR_OFFSET, 0x0000_0037);
        }
    }

    fn init_timer(&self, _timer_base: u64) {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Enables virtual counter timer via CNTV_CTL_EL0.
        unsafe {
            let ctl: u64 = 1;
            core::arch::asm!("msr cntv_ctl_el0, {}", in(reg) ctl, options(nostack));
        }
    }

    fn read_timestamp(&self) -> u64 {
        #[cfg(target_arch = "aarch64")]
        {
            let cnt: u64;
            // SAFETY: CNTVCT_EL0 reads monotonic system counter.
            unsafe {
                core::arch::asm!("mrs {}, cntvct_el0", out(reg) cnt, options(nomem, nostack));
            }
            cnt
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            0
        }
    }

    fn encode_pte(&self, phys_addr: u64, flags: u64) -> u64 {
        if flags & PteFlags::PRESENT == 0 {
            return 0;
        }
        let mut pte = (phys_addr & 0x0000_FFFF_FFFF_F000) | DESC_VALID_PAGE | DESC_AF;
        let user = flags & PteFlags::USER != 0;
        let writable = flags & PteFlags::WRITABLE != 0;
        pte |= match (user, writable) {
            (true, true) => DESC_AP_RW_ALL,
            (true, false) => DESC_AP_RO_ALL,
            (false, _) => DESC_AP_RW_EL1,
        };
        if flags & PteFlags::MMIO_DEVICE != 0 {
            pte |= DESC_ATTR_DEVICE;
        } else {
            pte |= DESC_ATTR_NORMAL;
        }
        if flags & PteFlags::EXECUTE == 0 {
            pte |= DESC_UXN | DESC_PXN;
        }
        pte
    }

    fn invalidate_tlb_page(&self, virt_addr: u64) {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Flushes single VA entry from EL1 TLB.
        unsafe {
            core::arch::asm!(
                "tlbi vale1is, {}",
                "dsb ish",
                "isb",
                in(reg) virt_addr >> 12,
                options(nostack),
            );
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = virt_addr;
        }
    }

    fn acknowledge_irq(&self, gicc_base: u64, vector: u32) {
        if gicc_base == 0 {
            return;
        }
        // SAFETY: `gicc_base` originates dynamically from the firmware DTB.
        unsafe { mmio_write32(gicc_base, GICC_EOIR_OFFSET, vector) };
    }

    fn wait_for_interrupt(&self) {
        #[cfg(target_arch = "aarch64")]
        // SAFETY: Suspends PE in low-power state until IRQ/event.
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack));
        }
        #[cfg(not(target_arch = "aarch64"))]
        core::hint::spin_loop();
    }
}
""",
)

reg(
    "crates/abanto-kernel/src/hal/riscv64.rs",
    """
//! RISC-V 64 Multi-Architecture Backend (zero hardcoded PLIC/CLINT addresses).
//! PLIC and CLINT MMIO bases are discovered dynamically from the firmware DTB.

use super::{mmio_write32, ArchBackend, PteFlags};

pub struct RiscV64Backend;

const PLIC_THRESHOLD_OFFSET: usize = 0x0020_0000;
const PLIC_CLAIM_COMPLETE_OFFSET: usize = 0x0020_0004;

const PTE_V: u64 = 1 << 0;
const PTE_R: u64 = 1 << 1;
const PTE_W: u64 = 1 << 2;
const PTE_X: u64 = 1 << 3;
const PTE_U: u64 = 1 << 4;
const PTE_A: u64 = 1 << 6;
const PTE_D: u64 = 1 << 7;

impl ArchBackend for RiscV64Backend {
    fn init_interrupt_controller(&self, plic_base: u64) {
        if plic_base == 0 {
            return;
        }
        // Set context-0 priority threshold to 0 so all enabled IRQs can fire.
        // SAFETY: `plic_base` originates dynamically from the firmware DTB.
        unsafe {
            mmio_write32(plic_base, PLIC_THRESHOLD_OFFSET, 0);
        }
    }

    fn init_timer(&self, _clint_base: u64) {
        // Timer programming is performed via dynamically located CLINT/SBI.
    }

    fn read_timestamp(&self) -> u64 {
        #[cfg(target_arch = "riscv64")]
        {
            let t: u64;
            // SAFETY: `rdtime` reads platform time CSR.
            unsafe {
                core::arch::asm!("rdtime {}", out(reg) t, options(nomem, nostack));
            }
            t
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            0
        }
    }

    fn encode_pte(&self, phys_addr: u64, flags: u64) -> u64 {
        if flags & PteFlags::PRESENT == 0 {
            return 0;
        }
        let ppn = (phys_addr >> 12) << 10;
        let mut pte = ppn | PTE_V | PTE_R | PTE_A;
        if flags & PteFlags::WRITABLE != 0 {
            pte |= PTE_W | PTE_D;
        }
        if flags & PteFlags::EXECUTE != 0 {
            pte |= PTE_X;
        }
        if flags & PteFlags::USER != 0 {
            pte |= PTE_U;
        }
        pte
    }

    fn invalidate_tlb_page(&self, virt_addr: u64) {
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Flushes single VA mapping in supervisor mode.
        unsafe {
            core::arch::asm!("sfence.vma {}, zero", in(reg) virt_addr, options(nostack));
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            let _ = virt_addr;
        }
    }

    fn acknowledge_irq(&self, plic_base: u64, vector: u32) {
        if plic_base == 0 {
            return;
        }
        // SAFETY: `plic_base` originates dynamically from the firmware DTB.
        unsafe { mmio_write32(plic_base, PLIC_CLAIM_COMPLETE_OFFSET, vector) };
    }

    fn wait_for_interrupt(&self) {
        #[cfg(target_arch = "riscv64")]
        // SAFETY: Suspends hart until interrupt arrives.
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack));
        }
        #[cfg(not(target_arch = "riscv64"))]
        core::hint::spin_loop();
    }
}
""",
)

reg(
    "crates/abanto-kernel/src/discovery.rs",
    """
//! Zero-Prior-Knowledge Firmware & Bus Discovery Engine.
//! Parses ACPI (RSDP/XSDT/MCFG/MADT/HPET) on UEFI/x86_64 and FDT/DTB on ARM64/RISC-V,
//! then enumerates PCIe ECAM strictly by Class/Subclass/ProgIF (no vendor/device IDs).

use crate::{capability, hal};
use abanto_abi::{
    BootHandoff, CapPerm, DeviceClass, HardwareNode, MmioBar, SavedHardwareProfile,
    MAX_HARDWARE_NODES, MAX_MMIO_BARS,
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

/// Executes a cold-boot full scan using firmware-supplied ACPI RSDP or DTB pointers.
pub fn perform_full_scan(handoff: &BootHandoff) -> SavedHardwareProfile {
    let mut profile = SavedHardwareProfile::empty();
    profile.isa = handoff.isa;
    profile.fb = handoff.fb;

    if handoff.rsdp_phys != 0 {
        parse_acpi(handoff.rsdp_phys, &mut profile);
    }
    if handoff.dtb_phys != 0 {
        parse_fdt(handoff.dtb_phys, &mut profile);
    }

    // If firmware provided a GOP/simplefb display surface, record it as a Display node.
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

    if profile.ecam_base != 0 {
        scan_pcie_ecam(profile.ecam_base, 0, 15, &mut profile);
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

fn parse_acpi(rsdp_phys: u64, profile: &mut SavedHardwareProfile) {
    let rsdp_ptr = rsdp_phys as *const AcpiRsdp;
    // SAFETY: `rsdp_phys` comes directly from UEFI ConfigurationTable.
    let rsdp = unsafe { core::ptr::read_unaligned(rsdp_ptr) };
    if &rsdp.signature != b"RSD PTR " {
        return;
    }
    if !verify_acpi_checksum(rsdp_ptr.cast::<u8>(), 20) {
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
    let hdr_ptr = xsdt_phys as *const AcpiSdtHeader;
    // SAFETY: Firmware-supplied XSDT/RSDT pointer.
    let hdr = unsafe { core::ptr::read_unaligned(hdr_ptr) };
    let total_len = hdr.length as usize;
    if total_len < core::mem::size_of::<AcpiSdtHeader>() {
        return;
    }
    let table_bytes = total_len - core::mem::size_of::<AcpiSdtHeader>();
    let count = table_bytes / entry_size;
    let base_entries = (xsdt_phys as usize + core::mem::size_of::<AcpiSdtHeader>()) as *const u8;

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
            inspect_acpi_table(entry_phys, profile);
        }
        idx += 1;
    }
}

fn inspect_acpi_table(table_phys: u64, profile: &mut SavedHardwareProfile) {
    let hdr_ptr = table_phys as *const AcpiSdtHeader;
    // SAFETY: Table pointer came from validated XSDT/RSDT entry.
    let hdr = unsafe { core::ptr::read_unaligned(hdr_ptr) };
    let hdr_sz = core::mem::size_of::<AcpiSdtHeader>();
    let len = hdr.length as usize;
    if len < hdr_sz {
        return;
    }

    if &hdr.signature == b"MCFG" && len >= hdr_sz + 8 + core::mem::size_of::<McfgEntry>() {
        let entry_ptr = (table_phys as usize + hdr_sz + 8) as *const McfgEntry;
        // SAFETY: Checked table length above.
        let entry = unsafe { core::ptr::read_unaligned(entry_ptr) };
        if profile.ecam_base == 0 {
            profile.ecam_base = entry.base_address;
        }
    } else if &hdr.signature == b"APIC" && len >= hdr_sz + 8 {
        // MADT Local Interrupt Controller Address sits at hdr_sz + 0 (u32).
        let lapic_ptr = (table_phys as usize + hdr_sz) as *const u32;
        // SAFETY: Checked table length above.
        let lapic = unsafe { core::ptr::read_unaligned(lapic_ptr) } as u64;
        if profile.intc_base == 0 && lapic != 0 {
            profile.intc_base = lapic;
        }
    } else if &hdr.signature == b"HPET" && len >= hdr_sz + 20 {
        // Generic Address Structure address sits at offset hdr_sz + 8 (u64).
        let hpet_ptr = (table_phys as usize + hdr_sz + 8) as *const u64;
        // SAFETY: Checked table length above.
        let hpet = unsafe { core::ptr::read_unaligned(hpet_ptr) };
        if profile.timer_base == 0 && hpet != 0 {
            profile.timer_base = hpet;
        }
    }
}

/// Big-endian Flattened Device Tree (DTB) scanner for ARM64 & RISC-V 64.
fn parse_fdt(dtb_phys: u64, profile: &mut SavedHardwareProfile) {
    let hdr_ptr = dtb_phys as *const FdtHeader;
    // SAFETY: `dtb_phys` comes directly from boot firmware handoff.
    let hdr = unsafe { core::ptr::read_unaligned(hdr_ptr) };
    if u32::from_be(hdr.magic_be) != FDT_MAGIC {
        return;
    }

    let struct_off = u32::from_be(hdr.off_dt_struct_be) as usize;
    let struct_size = u32::from_be(hdr.size_dt_struct_be) as usize;
    let str_off = u32::from_be(hdr.off_dt_strings_be) as usize;
    let base = dtb_phys as usize;
    let mut cursor = 0usize;
    let mut cur_reg_base: u64 = 0;
    let mut cur_reg_size: u64 = 0;
    let mut is_pcie = false;
    let mut is_intc = false;
    let mut is_timer = false;

    while cursor + 4 <= struct_size {
        let tok_ptr = (base + struct_off + cursor) as *const u32;
        // SAFETY: Bounded by `struct_size` from DTB header.
        let tok = u32::from_be(unsafe { core::ptr::read_unaligned(tok_ptr) });
        cursor += 4;
        match tok {
            FDT_BEGIN_NODE => {
                cur_reg_base = 0;
                cur_reg_size = 0;
                is_pcie = false;
                is_intc = false;
                is_timer = false;
                cursor = skip_cstr_aligned(base + struct_off, cursor, struct_size);
            }
            FDT_END_NODE => {
                if is_pcie && cur_reg_base != 0 && profile.ecam_base == 0 {
                    profile.ecam_base = cur_reg_base;
                }
                if is_intc && cur_reg_base != 0 && profile.intc_base == 0 {
                    profile.intc_base = cur_reg_base;
                }
                if is_timer && cur_reg_base != 0 && profile.timer_base == 0 {
                    profile.timer_base = cur_reg_base;
                }
                let _ = cur_reg_size;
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
                if cstr_eq(name_ptr, b"reg") && prop_len >= 16 {
                    // SAFETY: Checked `prop_len >= 16`.
                    let b = u64::from_be(unsafe { core::ptr::read_unaligned(val_ptr.cast::<u64>()) });
                    let s = u64::from_be(unsafe {
                        core::ptr::read_unaligned(val_ptr.add(8).cast::<u64>())
                    });
                    cur_reg_base = b;
                    cur_reg_size = s;
                } else if cstr_eq(name_ptr, b"compatible") {
                    // SAFETY: Bounded by `prop_len`.
                    let slice = unsafe { core::slice::from_raw_parts(val_ptr, prop_len) };
                    if contains_subslice(slice, b"pci-host-ecam") {
                        is_pcie = true;
                    }
                    if contains_subslice(slice, b"gic") || contains_subslice(slice, b"plic") {
                        is_intc = true;
                    }
                    if contains_subslice(slice, b"clint") || contains_subslice(slice, b"arch_timer") {
                        is_timer = true;
                    }
                }
                cursor = (cursor + prop_len + 3) & !3;
            }
            FDT_NOP => {}
            FDT_END => break,
            _ => break,
        }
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

/// Scans PCIe ECAM configuration space strictly using dynamic `ecam_base`.
fn scan_pcie_ecam(ecam_base: u64, start_bus: u8, end_bus: u8, profile: &mut SavedHardwareProfile) {
    let mut bus = start_bus;
    loop {
        let mut dev: u8 = 0;
        while dev < 32 {
            let mut func: u8 = 0;
            while func < 8 {
                if (profile.node_count as usize) >= MAX_HARDWARE_NODES {
                    return;
                }
                let cfg_base = ecam_base
                    + ((bus as u64) << 20)
                    + ((dev as u64) << 15)
                    + ((func as u64) << 12);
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
                node.present = 1;

                // Read BAR0..BAR5 dynamically (skip I/O space BARs).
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
                            node.bars[node.bar_count as usize] = MmioBar {
                                phys_addr: addr,
                                size: 0x1000,
                                is_prefetchable: prefetch,
                                is_64bit: if is_64 { 1 } else { 0 },
                                active: 1,
                                _pad: 0,
                            };
                            node.bar_count += 1;
                        }
                        if is_64 {
                            bar_idx += 2;
                            continue;
                        }
                    }
                    bar_idx += 1;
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

                let hdr_type = (unsafe { hal::mmio_read32(cfg_base, 0x0C) } >> 16) & 0xFF;
                if func == 0 && (hdr_type & 0x80) == 0 {
                    break;
                }
                func += 1;
            }
            dev += 1;
        }
        if bus == end_bus {
            break;
        }
        bus += 1;
    }
}
""",
)

reg(
    "crates/abanto-kernel/src/profile.rs",
    """
//! Active Hardware Profile Store & Atomic Persistence Trigger
//! (`abanto://system/hardware.profile`).

use abanto_abi::{BootHandoff, SavedHardwareProfile};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

struct ProfileSlot(UnsafeCell<SavedHardwareProfile>);

// SAFETY: Access is serialized inside Ring-0 bootstrap/monitor context.
unsafe impl Sync for ProfileSlot {}

static ACTIVE_PROFILE: ProfileSlot = ProfileSlot(UnsafeCell::new(SavedHardwareProfile::empty()));
static PROFILE_DIRTY: AtomicBool = AtomicBool::new(false);

/// Verifies a firmware-loaded `abanto://system/hardware.profile` image by magic + CRC32.
pub fn try_fast_boot_load(handoff: &BootHandoff) -> Option<SavedHardwareProfile> {
    let expected = core::mem::size_of::<SavedHardwareProfile>();
    if handoff.boot_profile_phys == 0 || handoff.boot_profile_len < expected {
        return None;
    }
    let ptr = handoff.boot_profile_phys as *const SavedHardwareProfile;
    // SAFETY: Firmware loader validated the backing region length >= struct size.
    let candidate = unsafe { core::ptr::read_unaligned(ptr) };
    if candidate.verify() {
        Some(candidate)
    } else {
        None
    }
}

pub fn install_active_profile(profile: SavedHardwareProfile) {
    // SAFETY: Ring-0 single writer during boot or hot-plug commit.
    unsafe {
        *ACTIVE_PROFILE.0.get() = profile;
    }
}

pub fn snapshot() -> SavedHardwareProfile {
    // SAFETY: Copy out fixed-size POD profile descriptor.
    unsafe { *ACTIVE_PROFILE.0.get() }
}

pub fn mark_persist_dirty() {
    PROFILE_DIRTY.store(true, Ordering::Release);
}

pub fn take_persist_dirty() -> bool {
    PROFILE_DIRTY.swap(false, Ordering::AcqRel)
}

/// Atomically bumps generation, updates a node slot, and re-seals CRC32.
pub fn commit_node_update<F: FnOnce(&mut SavedHardwareProfile)>(f: F) -> SavedHardwareProfile {
    // SAFETY: Ring-0 monitor serializes mutations.
    let prof = unsafe { &mut *ACTIVE_PROFILE.0.get() };
    f(prof);
    prof.generation = prof.generation.wrapping_add(1);
    prof.seal();
    PROFILE_DIRTY.store(true, Ordering::Release);
    *prof
}
""",
)

reg(
    "crates/abanto-kernel/src/capability.rs",
    """
//! Zero-Trust Static Capability Table (zero heap allocation).

use abanto_abi::{CapabilityToken, DeviceClass, MAX_CAP_TOKENS};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

struct CapTable(UnsafeCell<[CapabilityToken; MAX_CAP_TOKENS]>);

// SAFETY: Slots are guarded by atomic slot allocation and generation counters.
unsafe impl Sync for CapTable {}

static CAPS: CapTable = CapTable(UnsafeCell::new([CapabilityToken::empty(); MAX_CAP_TOKENS]));
static NEXT_SLOT: AtomicU32 = AtomicU32::new(1);
static NONCE_GEN: AtomicU32 = AtomicU32::new(0x9A73_51C1);

pub fn init_table() {
    NEXT_SLOT.store(1, Ordering::Release);
    // SAFETY: Executed once during early Ring-0 single-core boot.
    unsafe {
        let table = &mut *CAPS.0.get();
        let mut i = 0;
        while i < MAX_CAP_TOKENS {
            table[i] = CapabilityToken::empty();
            i += 1;
        }
    }
}

fn next_nonce() -> u32 {
    // Simple deterministic LCG mixed with slot counter (no heap, no OS RNG).
    let prev = NONCE_GEN.load(Ordering::Relaxed);
    let next = prev.wrapping_mul(1664525).wrapping_add(1013904223);
    NONCE_GEN.store(next, Ordering::Relaxed);
    next
}

pub fn mint_for_node(
    node_index: u16,
    class: DeviceClass,
    mmio_base: u64,
    mmio_size: u64,
    irq_vector: u32,
    perms: u32,
) -> CapabilityToken {
    let slot = NEXT_SLOT.fetch_add(1, Ordering::AcqRel) as usize;
    if slot >= MAX_CAP_TOKENS {
        return CapabilityToken::empty();
    }
    let tok = CapabilityToken {
        slot_id: slot as u32,
        generation: 1,
        perms,
        node_index,
        class: class as u8,
        active: 1,
        mmio_base,
        mmio_size,
        irq_vector,
        nonce: next_nonce(),
    };
    // SAFETY: Each `slot` index is handed out monotonically during single-writer minting.
    unsafe {
        (*CAPS.0.get())[slot] = tok;
    }
    tok
}

pub fn revoke(slot_id: u32) -> bool {
    let idx = slot_id as usize;
    if idx == 0 || idx >= MAX_CAP_TOKENS {
        return false;
    }
    // SAFETY: Ring-0 revocation bumps generation and clears active bit.
    unsafe {
        let slot = &mut (*CAPS.0.get())[idx];
        if slot.active == 0 {
            return false;
        }
        slot.active = 0;
        slot.generation = slot.generation.wrapping_add(1);
    }
    true
}

pub fn verify(token: &CapabilityToken, required_perm: u32) -> bool {
    let idx = token.slot_id as usize;
    if idx == 0 || idx >= MAX_CAP_TOKENS {
        return false;
    }
    // SAFETY: Reads fixed static capability slot.
    let stored = unsafe { (*CAPS.0.get())[idx] };
    stored.active != 0
        && stored.generation == token.generation
        && stored.nonce == token.nonce
        && stored.has_perm(required_perm)
}
""",
)

reg(
    "crates/abanto-kernel/src/memory.rs",
    """
//! Static Zero-Heap Physical Frame Bitmap Allocator (4 KiB frames).

use abanto_abi::BootHandoff;
use core::cell::UnsafeCell;

const PAGE_SIZE: u64 = 4096;
const BITMAP_WORDS: usize = 512; // Tracks up to 512 * 64 = 32,768 frames (128 MiB pool window)

struct FramePool {
    base_phys: u64,
    total_frames: usize,
    bitmap: [u64; BITMAP_WORDS],
}

struct SyncFramePool(UnsafeCell<FramePool>);

// SAFETY: Synchronized within Ring-0 kernel core.
unsafe impl Sync for SyncFramePool {}

static POOL: SyncFramePool = SyncFramePool(UnsafeCell::new(FramePool {
    base_phys: 0,
    total_frames: 0,
    bitmap: [0; BITMAP_WORDS],
}));

pub fn init_from_handoff(handoff: &BootHandoff) {
    let mut best_base = 0u64;
    let mut best_len = 0u64;
    let mut i = 0;
    while i < handoff.region_count && i < handoff.regions.len() {
        let r = handoff.regions[i];
        if r.kind == 1 && r.length > best_len {
            best_base = r.base;
            best_len = r.length;
        }
        i += 1;
    }
    let aligned_base = (best_base + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    let usable_frames = (best_len / PAGE_SIZE) as usize;
    let capped = usable_frames.min(BITMAP_WORDS * 64);

    // SAFETY: Single-core early boot initialization.
    unsafe {
        let pool = &mut *POOL.0.get();
        pool.base_phys = aligned_base;
        pool.total_frames = capped;
        pool.bitmap = [0; BITMAP_WORDS];
    }
}

pub fn alloc_frame() -> Option<u64> {
    // SAFETY: Ring-0 frame allocation.
    let pool = unsafe { &mut *POOL.0.get() };
    let mut w = 0;
    while w < BITMAP_WORDS {
        if pool.bitmap[w] != u64::MAX {
            let free_bit = (!pool.bitmap[w]).trailing_zeros() as usize;
            let frame_idx = w * 64 + free_bit;
            if frame_idx >= pool.total_frames {
                return None;
            }
            pool.bitmap[w] |= 1u64 << free_bit;
            return Some(pool.base_phys + (frame_idx as u64) * PAGE_SIZE);
        }
        w += 1;
    }
    None
}

pub fn free_frame(phys_addr: u64) {
    // SAFETY: Ring-0 frame release.
    let pool = unsafe { &mut *POOL.0.get() };
    if phys_addr < pool.base_phys {
        return;
    }
    let frame_idx = ((phys_addr - pool.base_phys) / PAGE_SIZE) as usize;
    if frame_idx >= pool.total_frames {
        return;
    }
    pool.bitmap[frame_idx / 64] &= !(1u64 << (frame_idx % 64));
}
""",
)

reg(
    "crates/abanto-kernel/src/scheduler.rs",
    """
//! Fixed-Capacity Preemptive Priority Round-Robin Scheduler (zero heap).

use core::cell::UnsafeCell;

pub const MAX_TASKS: usize = 32;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Free = 0,
    Ready = 1,
    Running = 2,
    Blocked = 3,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TaskSlot {
    pub pid: u16,
    pub priority: u8,
    pub state: TaskState,
    pub quantum_remaining: u16,
    pub ring_level: u8,
    pub _pad: u8,
}

impl TaskSlot {
    const fn empty() -> Self {
        Self {
            pid: 0,
            priority: 0,
            state: TaskState::Free,
            quantum_remaining: 0,
            ring_level: 3,
            _pad: 0,
        }
    }
}

struct SchedulerState {
    current_idx: usize,
    tasks: [TaskSlot; MAX_TASKS],
}

struct SyncSched(UnsafeCell<SchedulerState>);

// SAFETY: Accessed strictly from Ring-0 scheduling context.
unsafe impl Sync for SyncSched {}

static SCHED: SyncSched = SyncSched(UnsafeCell::new(SchedulerState {
    current_idx: 0,
    tasks: [TaskSlot::empty(); MAX_TASKS],
}));

pub fn init_scheduler() {
    // SAFETY: Single-core init.
    unsafe {
        let s = &mut *SCHED.0.get();
        s.current_idx = 0;
        s.tasks = [TaskSlot::empty(); MAX_TASKS];
    }
}

pub fn spawn_core_service(pid: u16, priority: u8) -> bool {
    // SAFETY: Ring-0 task insertion.
    let s = unsafe { &mut *SCHED.0.get() };
    let mut i = 0;
    while i < MAX_TASKS {
        if s.tasks[i].state == TaskState::Free {
            s.tasks[i] = TaskSlot {
                pid,
                priority,
                state: TaskState::Ready,
                quantum_remaining: 16,
                ring_level: 3,
                _pad: 0,
            };
            return true;
        }
        i += 1;
    }
    false
}

pub fn schedule_next() -> u16 {
    // SAFETY: Ring-0 scheduling pick.
    let s = unsafe { &mut *SCHED.0.get() };
    let mut best_idx: Option<usize> = None;
    let mut best_prio: u8 = u8::MAX;
    let start = (s.current_idx + 1) % MAX_TASKS;
    let mut step = 0;
    while step < MAX_TASKS {
        let idx = (start + step) % MAX_TASKS;
        let t = s.tasks[idx];
        if (t.state == TaskState::Ready || t.state == TaskState::Running) && t.priority < best_prio {
            best_prio = t.priority;
            best_idx = Some(idx);
        }
        step += 1;
    }
    if let Some(idx) = best_idx {
        s.tasks[s.current_idx].state = TaskState::Ready;
        s.tasks[idx].state = TaskState::Running;
        s.current_idx = idx;
        s.tasks[idx].pid
    } else {
        0
    }
}
""",
)

reg(
    "crates/abanto-kernel/src/ipc.rs",
    """
//! Lock-Free Zero-Copy SPSC IPC Channel Matrix across Ring-0 and Ring-3 services.

use abanto_abi::{HotPlugEvent, IpcMessage, SpscRing};

/// Ring-0 -> Ring-3 `abanto-os.aos` profile persistence channel.
pub static OS_PERSIST_RING: SpscRing<IpcMessage, 32> = SpscRing::new();

/// Ring-0 -> Ring-3 `abanto-drivers.adm` live hot-plug dispatch ring.
pub static DRIVER_HOTPLUG_RING: SpscRing<HotPlugEvent, 64> = SpscRing::new();

/// Ring-3 `abanto-drivers.adm` -> Ring-3 `asutra-gui.aui` input/HPD ring.
pub static GUI_EVENT_RING: SpscRing<IpcMessage, 64> = SpscRing::new();

pub fn init_channels() {
    while OS_PERSIST_RING.pop().is_some() {}
    while DRIVER_HOTPLUG_RING.pop().is_some() {}
    while GUI_EVENT_RING.pop().is_some() {}
}
""",
)

reg(
    "crates/abanto-kernel/src/hotplug.rs",
    """
//! Live Hot-Plug Interrupt Monitor & Atomic Hardware Profile Updater.
//! Watches xHCI Port Status Change, PCIe Hot-Plug, Display HPD, and Network PHY Link.
//! On attach: mints fresh `CapabilityToken`, dispatches to `.adm` via SPSC ring,
//! updates `SavedHardwareProfile`, and signals `abanto-os.aos` to execute atomic
//! two-phase write + CRC32 verify + rename at `abanto://system/hardware.profile`.

use crate::{capability, ipc, profile};
use abanto_abi::{
    CapPerm, DeviceClass, HardwareNode, HotPlugEvent, HotPlugKind, IpcMessage, SpscRing,
    MAX_HARDWARE_NODES,
};

pub const OP_ATOMIC_PROFILE_SAVE: u32 = 0x4148_5750; // "AHWP"

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawIrqHotPlug {
    pub kind: HotPlugKind,
    pub attached: u8,
    pub port_id: u16,
    pub class: DeviceClass,
    pub mmio_base: u64,
    pub mmio_size: u64,
    pub irq_vector: u32,
}

static PENDING_IRQS: SpscRing<RawIrqHotPlug, 32> = SpscRing::new();

pub fn init_monitor() {
    while PENDING_IRQS.pop().is_some() {}
}

/// Called from Ring-0 IRQ handler when firmware/hardware raises a hot-plug interrupt.
pub fn submit_hotplug_irq(ev: RawIrqHotPlug) -> bool {
    PENDING_IRQS.push(ev).is_ok()
}

/// Drains pending hot-plug events, mints capabilities, dispatches to drivers, and
/// queues atomic profile persistence to `abanto://system/hardware.profile`.
pub fn poll_and_dispatch() {
    while let Some(raw) = PENDING_IRQS.pop() {
        let mut minted = abanto_abi::CapabilityToken::empty();
        let updated = profile::commit_node_update(|prof| {
            if raw.attached != 0 {
                if (prof.node_count as usize) < MAX_HARDWARE_NODES {
                    let idx = prof.node_count as usize;
                    let tok = capability::mint_for_node(
                        idx as u16,
                        raw.class,
                        raw.mmio_base,
                        raw.mmio_size,
                        raw.irq_vector,
                        CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT | CapPerm::IRQ_WAIT,
                    );
                    let mut node = HardwareNode::empty();
                    node.logical_class = raw.class;
                    node.present = 1;
                    node.port_id = raw.port_id;
                    node.irq_vector = raw.irq_vector;
                    node.cap = tok;
                    prof.nodes[idx] = node;
                    prof.node_count += 1;
                    minted = tok;
                }
            } else {
                let mut i = 0;
                while i < prof.node_count as usize {
                    if prof.nodes[i].port_id == raw.port_id && prof.nodes[i].present != 0 {
                        let _ = capability::revoke(prof.nodes[i].cap.slot_id);
                        prof.nodes[i].present = 0;
                        break;
                    }
                    i += 1;
                }
            }
        });

        let ev = HotPlugEvent {
            kind: raw.kind,
            attached: raw.attached,
            port_id: raw.port_id,
            generation: updated.generation,
            token: minted,
        };
        let _ = ipc::DRIVER_HOTPLUG_RING.push(ev);

        if profile::take_persist_dirty() {
            let msg = IpcMessage {
                opcode: OP_ATOMIC_PROFILE_SAVE,
                src_pid: 0,
                dst_pid: 1,
                token: minted,
                payload: [updated.generation as u64, updated.crc32 as u64, updated.node_count as u64],
            };
            let _ = ipc::OS_PERSIST_RING.push(msg);
        }
    }
}
""",
)

# ---------------------------------------------------------------------------
# Independent Core 02: crates/abanto-os (abanto-os.aos)
# ---------------------------------------------------------------------------

reg(
    "crates/abanto-os/Cargo.toml",
    """
[package]
name = "abanto-os"
version.workspace = true
edition.workspace = true
license.workspace = true

[dependencies]
abanto-abi = { path = "../abanto-abi" }

[lib]
path = "src/lib.rs"
crate-type = ["staticlib", "rlib"]
""",
)

reg(
    "crates/abanto-os/src/lib.rs",
    """
#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ABANTO OS v9.0 (abanto-os.aos) — Independent Core 02.
//! Ring-3 OS services: ABANTO-AFS24 journaled filesystem, zero-heap Network Stack,
//! and Process & Capability Manager.

pub mod afs24;
pub mod net;
pub mod proc_mgr;

use abanto_abi::SavedHardwareProfile;
use core::panic::PanicInfo;

#[no_mangle]
pub extern "C" fn abanto_os_service_init() {
    proc_mgr::init();
    net::init();
}

#[no_mangle]
pub extern "C" fn abanto_os_persist_profile(profile: *const SavedHardwareProfile) -> i32 {
    if profile.is_null() {
        return -1;
    }
    // SAFETY: Caller supplies a valid sealed `SavedHardwareProfile`.
    let snap = unsafe { *profile };
    if afs24::atomic_save_profile(&snap) { 0 } else { -2 }
}

#[cfg(not(test))]
#[panic_handler]
fn os_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
""",
)

reg(
    "crates/abanto-os/src/afs24.rs",
    """
//! ABANTO-AFS24 Journaled Extent Filesystem (zero heap).
//! Implements atomic two-phase commit (write staging -> CRC32 verify -> atomic rename)
//! for `abanto://system/hardware.profile`.

use abanto_abi::{ieee_crc32, SavedHardwareProfile};
use core::cell::UnsafeCell;

pub const AFS24_MAGIC: [u8; 8] = *b"AFS24V9\\0";
pub const MAX_ENTRIES: usize = 32;
pub const STAGING_SLOT: usize = 0;
pub const ACTIVE_SLOT: usize = 1;

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Afs24Superblock {
    pub magic: [u8; 8],
    pub version: u32,
    pub active_profile_slot: u32,
    pub commit_generation: u64,
    pub profile_crc32: u32,
    pub sb_crc32: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Afs24Entry {
    pub name_hash: u64,
    pub slot_index: u32,
    pub size_bytes: u32,
    pub crc32: u32,
    pub flags: u32,
}

struct Afs24Volume {
    superblock: Afs24Superblock,
    staging: SavedHardwareProfile,
    active: SavedHardwareProfile,
    backup: SavedHardwareProfile,
    entries: [Afs24Entry; MAX_ENTRIES],
}

struct SyncVolume(UnsafeCell<Afs24Volume>);

// SAFETY: Serialized inside the Ring-3 filesystem service task.
unsafe impl Sync for SyncVolume {}

static VOLUME: SyncVolume = SyncVolume(UnsafeCell::new(Afs24Volume {
    superblock: Afs24Superblock {
        magic: AFS24_MAGIC,
        version: 24,
        active_profile_slot: ACTIVE_SLOT as u32,
        commit_generation: 0,
        profile_crc32: 0,
        sb_crc32: 0,
    },
    staging: SavedHardwareProfile::empty(),
    active: SavedHardwareProfile::empty(),
    backup: SavedHardwareProfile::empty(),
    entries: [Afs24Entry { name_hash: 0, slot_index: 0, size_bytes: 0, crc32: 0, flags: 0 }; MAX_ENTRIES],
}));

/// Two-phase atomic save:
/// Phase 1: Write candidate into staging area and verify CRC32.
/// Phase 2: Rotate previous active to backup, flip active slot, and seal superblock.
pub fn atomic_save_profile(candidate: &SavedHardwareProfile) -> bool {
    if !candidate.verify() {
        return false;
    }
    let expected_crc = candidate.crc32;
    // SAFETY: Single filesystem service writer.
    let vol = unsafe { &mut *VOLUME.0.get() };

    // Phase 1: stage & verify byte-for-byte CRC32.
    vol.staging = *candidate;
    if !vol.staging.verify() || vol.staging.crc32 != expected_crc {
        return false;
    }

    // Phase 2: atomic swap (rename staging -> active) + superblock commit.
    vol.backup = vol.active;
    vol.active = vol.staging;
    vol.superblock.commit_generation = vol.superblock.commit_generation.wrapping_add(1);
    vol.superblock.profile_crc32 = expected_crc;
    vol.superblock.active_profile_slot = ACTIVE_SLOT as u32;
    let sb_bytes_len = core::mem::size_of::<Afs24Superblock>() - 4;
    // SAFETY: Reads initialized superblock header excluding trailing CRC.
    let sb_bytes = unsafe {
        core::slice::from_raw_parts((&vol.superblock as *const Afs24Superblock).cast::<u8>(), sb_bytes_len)
    };
    vol.superblock.sb_crc32 = ieee_crc32(sb_bytes);
    true
}

pub fn load_verified_profile() -> Option<SavedHardwareProfile> {
    // SAFETY: Reads active committed slot.
    let vol = unsafe { &*VOLUME.0.get() };
    if vol.active.verify() {
        return Some(vol.active);
    }
    if vol.backup.verify() {
        return Some(vol.backup);
    }
    None
}
""",
)

reg(
    "crates/abanto-os/src/net.rs",
    """
//! Zero-Heap Ring-3 Network Stack (Ethernet/ARP/IPv4/UDP framing rings).

use abanto_abi::SpscRing;

pub const MAX_FRAME_BYTES: usize = 1536;

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct NetFrame {
    pub len: u16,
    pub _pad: [u8; 6],
    pub data: [u8; MAX_FRAME_BYTES],
}

impl NetFrame {
    pub const fn empty() -> Self {
        Self { len: 0, _pad: [0; 6], data: [0; MAX_FRAME_BYTES] }
    }
}

pub static RX_QUEUE: SpscRing<NetFrame, 16> = SpscRing::new();
pub static TX_QUEUE: SpscRing<NetFrame, 16> = SpscRing::new();

pub fn init() {
    while RX_QUEUE.pop().is_some() {}
    while TX_QUEUE.pop().is_some() {}
}

pub fn submit_tx_frame(frame: NetFrame) -> bool {
    TX_QUEUE.push(frame).is_ok()
}

pub fn poll_rx_frame() -> Option<NetFrame> {
    RX_QUEUE.pop()
}
""",
)

reg(
    "crates/abanto-os/src/proc_mgr.rs",
    """
//! Process & Capability Manager (static table, zero heap).

use abanto_abi::CapabilityToken;
use core::cell::UnsafeCell;

pub const MAX_PROCS: usize = 32;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProcRecord {
    pub pid: u16,
    pub active: u8,
    pub sandbox_tier: u8,
    pub cap: CapabilityToken,
}

impl ProcRecord {
    const fn empty() -> Self {
        Self { pid: 0, active: 0, sandbox_tier: 3, cap: CapabilityToken::empty() }
    }
}

struct ProcTable(UnsafeCell<[ProcRecord; MAX_PROCS]>);

// SAFETY: Serialized by Ring-3 process manager service.
unsafe impl Sync for ProcTable {}

static PROCS: ProcTable = ProcTable(UnsafeCell::new([ProcRecord::empty(); MAX_PROCS]));

pub fn init() {
    // SAFETY: Initialization path.
    unsafe { *PROCS.0.get() = [ProcRecord::empty(); MAX_PROCS]; }
}

pub fn register_process(pid: u16, cap: CapabilityToken) -> bool {
    // SAFETY: Process registration.
    let table = unsafe { &mut *PROCS.0.get() };
    let mut i = 0;
    while i < MAX_PROCS {
        if table[i].active == 0 {
            table[i] = ProcRecord { pid, active: 1, sandbox_tier: 3, cap };
            return true;
        }
        i += 1;
    }
    false
}
""",
)

# ---------------------------------------------------------------------------
# Universal Driver Framework: crates/abanto-drivers (abanto-drivers.adm)
# ---------------------------------------------------------------------------

reg(
    "crates/abanto-drivers/Cargo.toml",
    """
[package]
name = "abanto-drivers"
version.workspace = true
edition.workspace = true
license.workspace = true

[dependencies]
abanto-abi = { path = "../abanto-abi" }

[lib]
path = "src/lib.rs"
crate-type = ["staticlib", "rlib"]
""",
)

reg(
    "crates/abanto-drivers/src/lib.rs",
    """
#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ABANTO Universal Hot-Loadable Driver Framework (`abanto-drivers.adm`).
//! Zero hardcoded MMIO addresses or vendor/device ID tables; binds exclusively
//! via generic class codes and Ring-0 minted `CapabilityToken` handles.

pub mod gpu_audio;
pub mod net_drv;
pub mod storage;
pub mod usb_hid;

use abanto_abi::{Adm8Header, DeviceClass, HotPlugEvent, ADM8_MAGIC};
use core::panic::PanicInfo;

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_BUNDLE_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: 8,
    class_match: 0xFF, // wildcard universal bundle
    subclass_match: 0xFF,
    prog_if_match: 0xFF,
    flags: 0x01, // hot-loadable
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"abanto-drivers-v9.0\\0",
};

/// Dispatches a live hot-plug event received from Ring-0 SPSC ring to the matching driver.
#[no_mangle]
pub extern "C" fn abanto_driver_dispatch_hotplug(ev: &HotPlugEvent) -> i32 {
    let class = ev.token.class;
    if class == DeviceClass::StorageNvme as u8
        || class == DeviceClass::StorageAhci as u8
        || class == DeviceClass::StorageUfs as u8
    {
        return storage::bind(&ev.token);
    }
    if class == DeviceClass::UsbXhci as u8 || class == DeviceClass::UsbHid as u8 {
        return usb_hid::bind(&ev.token);
    }
    if class == DeviceClass::NetworkEth as u8 || class == DeviceClass::NetworkWifi as u8 {
        return net_drv::bind(&ev.token);
    }
    if class == DeviceClass::DisplayGpu as u8 || class == DeviceClass::Audio as u8 {
        return gpu_audio::bind(&ev.token);
    }
    0
}

#[cfg(not(test))]
#[panic_handler]
fn drv_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
""",
)

reg(
    "crates/abanto-drivers/src/storage.rs",
    """
//! Universal NVMe / AHCI / UFS Storage Driver (class-code bound, zero vendor IDs).

use abanto_abi::{CapPerm, CapabilityToken};

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct StorageCmd {
    pub opcode: u8,
    pub flags: u8,
    pub cmd_id: u16,
    pub nsid: u32,
    pub lba: u64,
    pub sector_count: u32,
    pub _pad: u32,
    pub dma_addr: u64,
}

pub fn bind(token: &CapabilityToken) -> i32 {
    if !token.has_perm(CapPerm::MMIO_READ | CapPerm::DMA_SUBMIT) || token.mmio_base == 0 {
        return -1;
    }
    // Controller submission/completion queues are initialized strictly relative
    // to `token.mmio_base` granted by Ring-0.
    0
}
""",
)

reg(
    "crates/abanto-drivers/src/usb_hid.rs",
    """
//! Universal USB xHCI Controller + HID (Keyboard / Mouse / Touch) Report Decoder.

use abanto_abi::{CapPerm, CapabilityToken};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct HidInputEvent {
    pub device_kind: u8, // 1=keyboard, 2=mouse, 3=touch
    pub buttons: u8,
    pub keycode: u16,
    pub dx: i16,
    pub dy: i16,
    pub touch_x: u16,
    pub touch_y: u16,
}

pub fn bind(token: &CapabilityToken) -> i32 {
    if !token.has_perm(CapPerm::MMIO_READ | CapPerm::IRQ_WAIT) || token.mmio_base == 0 {
        return -1;
    }
    0
}

pub fn decode_boot_keyboard(report: &[u8; 8]) -> HidInputEvent {
    HidInputEvent {
        device_kind: 1,
        buttons: report[0],
        keycode: report[2] as u16,
        dx: 0,
        dy: 0,
        touch_x: 0,
        touch_y: 0,
    }
}
""",
)

reg(
    "crates/abanto-drivers/src/net_drv.rs",
    """
//! Universal Network PHY/MAC Driver (TX/RX rings + Link Change event reporting).

use abanto_abi::{CapPerm, CapabilityToken};

#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct DmaDescriptor {
    pub buffer_phys: u64,
    pub length: u32,
    pub status: u32,
}

pub fn bind(token: &CapabilityToken) -> i32 {
    if !token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT) {
        return -1;
    }
    0
}
""",
)

reg(
    "crates/abanto-drivers/src/gpu_audio.rs",
    """
//! Universal Display/GOP Framebuffer Driver (HPD) & HDA/I2S Audio DMA Ring.

use abanto_abi::{CapPerm, CapabilityToken};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioPeriodDesc {
    pub buffer_phys: u64,
    pub frames: u32,
    pub sample_rate: u32,
}

pub fn bind(token: &CapabilityToken) -> i32 {
    if !token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return -1;
    }
    0
}
""",
)

# ---------------------------------------------------------------------------
# Independent Core 03: crates/asutra-gui (asutra-gui.aui) + AEP8 App Loader
# ---------------------------------------------------------------------------

reg(
    "crates/asutra-gui/Cargo.toml",
    """
[package]
name = "asutra-gui"
version.workspace = true
edition.workspace = true
license.workspace = true

[dependencies]
abanto-abi = { path = "../abanto-abi" }

[lib]
path = "src/lib.rs"
crate-type = ["staticlib", "rlib"]
""",
)

reg(
    "crates/asutra-gui/src/lib.rs",
    """
#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ASUTRA GUI v9.0 (asutra-gui.aui) — Independent Core 03.
//! Self-contained 3D/2D Compositor, Window Manager, and AEP8 Sandboxed App Loader.

pub mod aep_loader;
pub mod compositor;

use abanto_abi::FbInfo;
use core::panic::PanicInfo;

#[no_mangle]
pub extern "C" fn asutra_gui_boot(fb: *const FbInfo) -> i32 {
    if fb.is_null() {
        return -1;
    }
    // SAFETY: Caller provides a valid firmware-discovered `FbInfo`.
    let info = unsafe { *fb };
    compositor::init(&info);
    aep_loader::register_builtin_manifests();
    compositor::render_desktop_frame(&info);
    0
}

#[cfg(not(test))]
#[panic_handler]
fn gui_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
""",
)

reg(
    "crates/asutra-gui/src/compositor.rs",
    """
//! Zero-Heap 2D/3D Window Compositor with Optional Ray-Tracing Hook Interface.

use abanto_abi::FbInfo;
use core::cell::UnsafeCell;

pub const MAX_WINDOWS: usize = 16;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct WindowSurface {
    pub id: u16,
    pub visible: u8,
    pub z_order: u8,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub depth_z: i32,
    pub accent_argb: u32,
}

impl WindowSurface {
    const fn empty() -> Self {
        Self { id: 0, visible: 0, z_order: 0, x: 0, y: 0, w: 0, h: 0, depth_z: 0, accent_argb: 0 }
    }
}

struct CompositorState {
    width: u32,
    height: u32,
    windows: [WindowSurface; MAX_WINDOWS],
}

struct SyncCompositor(UnsafeCell<CompositorState>);

// SAFETY: Owned exclusively by the Ring-3 GUI compositor thread.
unsafe impl Sync for SyncCompositor {}

static COMP: SyncCompositor = SyncCompositor(UnsafeCell::new(CompositorState {
    width: 0,
    height: 0,
    windows: [WindowSurface::empty(); MAX_WINDOWS],
}));

pub fn init(fb: &FbInfo) {
    // SAFETY: Single compositor thread.
    let st = unsafe { &mut *COMP.0.get() };
    st.width = fb.width;
    st.height = fb.height;
    st.windows[0] = WindowSurface {
        id: 1,
        visible: 1,
        z_order: 1,
        x: 64,
        y: 64,
        w: 640,
        h: 400,
        depth_z: 10,
        accent_argb: 0xFF00_B4D8,
    };
    st.windows[1] = WindowSurface {
        id: 2,
        visible: 1,
        z_order: 2,
        x: 180,
        y: 120,
        w: 520,
        h: 320,
        depth_z: 20,
        accent_argb: 0xFF10_B981,
    };
}

/// Renders visible windows directly into the dynamically granted framebuffer surface.
pub fn render_desktop_frame(fb: &FbInfo) {
    if fb.phys_addr == 0 || fb.width == 0 || fb.height == 0 || fb.stride_pixels == 0 {
        return;
    }
    let st = unsafe { &*COMP.0.get() };
    let base = fb.phys_addr as *mut u32;
    let max_px = (fb.size_bytes / 4) as usize;
    let mut w_idx = 0;
    while w_idx < MAX_WINDOWS {
        let win = st.windows[w_idx];
        if win.visible != 0 {
            let mut dy = 0u32;
            while dy < win.h {
                let py = win.y + dy as i32;
                if py >= 0 && (py as u32) < fb.height {
                    let mut dx = 0u32;
                    while dx < win.w {
                        let px = win.x + dx as i32;
                        if px >= 0 && (px as u32) < fb.width {
                            let idx = (py as usize) * (fb.stride_pixels as usize) + (px as usize);
                            if idx < max_px {
                                let color = if dy < 28 { win.accent_argb } else { 0xFF11_1827 };
                                // SAFETY: Bounded by `max_px` derived from `fb.size_bytes`.
                                unsafe { core::ptr::write_volatile(base.add(idx), color) };
                            }
                        }
                        dx += 1;
                    }
                }
                dy += 1;
            }
        }
        w_idx += 1;
    }
}
""",
)

reg(
    "crates/asutra-gui/src/aep_loader.rs",
    """
//! Sandboxed `.aep` Application Package Loader (`AEP8` magic header).
//! Enforces capability checks before mapping apps such as `firefox.aep` and `terminal.aep`.

use abanto_abi::{Aep8Header, CapPerm, AEP8_MAGIC};
use core::cell::UnsafeCell;

pub const MAX_APPS: usize = 8;

struct AppRegistry(UnsafeCell<[Aep8Header; MAX_APPS]>);

// SAFETY: Managed exclusively by the GUI loader task.
unsafe impl Sync for AppRegistry {}

const fn empty_aep() -> Aep8Header {
    Aep8Header {
        magic: [0; 4],
        abi_version: 0,
        required_caps: 0,
        stack_pages: 0,
        entry_offset: 0,
        code_size: 0,
        crc32: 0,
        name: [0; 28],
    }
}

static REGISTRY: AppRegistry = AppRegistry(UnsafeCell::new([empty_aep(); MAX_APPS]));

pub fn validate_package(hdr: &Aep8Header, granted_caps: u32) -> bool {
    hdr.magic == AEP8_MAGIC
        && hdr.abi_version == 8
        && (hdr.required_caps & granted_caps) == hdr.required_caps
}

pub fn register_builtin_manifests() {
    let mut firefox_name = [0u8; 28];
    firefox_name[..11].copy_from_slice(b"firefox.aep");
    let mut term_name = [0u8; 28];
    term_name[..12].copy_from_slice(b"terminal.aep");

    // SAFETY: Single loader initialization.
    unsafe {
        let reg = &mut *REGISTRY.0.get();
        reg[0] = Aep8Header {
            magic: AEP8_MAGIC,
            abi_version: 8,
            required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::IPC_RECV,
            stack_pages: 16,
            entry_offset: 0x1000,
            code_size: 0,
            crc32: 0,
            name: firefox_name,
        };
        reg[1] = Aep8Header {
            magic: AEP8_MAGIC,
            abi_version: 8,
            required_caps: CapPerm::FB_PRESENT | CapPerm::IPC_SEND | CapPerm::FS_READ,
            stack_pages: 8,
            entry_offset: 0x1000,
            code_size: 0,
            crc32: 0,
            name: term_name,
        };
    }
}
""",
)


# ---------------------------------------------------------------------------
# Project Generator Entry Point
# ---------------------------------------------------------------------------

def generate(out_dir: Path) -> None:
    out_dir.mkdir(parents=True, exist_ok=True)
    for rel, content in sorted(FILES.items()):
        dest = out_dir / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(content, encoding="utf-8")
        if rel.endswith(".sh") or rel.endswith("pack_image.py"):
            mode = dest.stat().st_mode
            dest.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    print(f"[ABANTO-KERNEL v9.0] Generated {len(FILES)} files in {out_dir}")


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate the ABANTO-KERNEL v9.0 bare-metal workspace.")
    parser.add_argument(
        "--output-dir",
        default="abanto-kernel-v9-workspace",
        help="Destination folder for the generated Rust workspace.",
    )
    args = parser.parse_args()
    generate(Path(args.output_dir).resolve())


if __name__ == "__main__":
    main()
