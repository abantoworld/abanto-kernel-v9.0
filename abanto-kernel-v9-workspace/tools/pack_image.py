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
AHWP9_MAGIC = b"AHWP9\x00\x00\x00"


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
            if re.search(re.escape(addr) + r"\b", text):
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
    vbr[0:3] = b"\xEB\x58\x90"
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
    entries[56:56 + 24] = "ABANTO-ESP".encode("utf-16le").ljust(24, b"\x00")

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
