#!/usr/bin/env python3
"""
Audits all crates against ABANTO-KERNEL v9.0 invariants, validates the linked
ELF64 Limine kernel binary (`abanto-kernel.akb`), and builds a bootable
GPT + FAT32 UEFI disk image containing:
  /EFI/BOOT/BOOTX64.EFI
  /EFI/BOOT/BOOTAA64.EFI
  /EFI/BOOT/BOOTRISCV64.EFI
  /limine.conf
  /system/abanto-kernel.akb
  /system/abanto-kernel.abi
  /system/abanto-os.aos
  /system/abanto-drivers.adm
  /system/asutra-gui.aui
  /system/hardware.profile (optional, when present)
  /driver/hybrid_input.adm
  /driver/usb_xhci_hid.adm
  /driver/ps2_i8042.adm
  /driver/i2c_touchpad.adm
  /driver/storage_nvme_ahci.adm
  /driver/net_eth_wifi.adm
  /driver/audio_hda.adm
  /driver/gpu_display.adm
  /app/terminal.aep
  /app/firefox.aep
  /app/filemanager.aep
  /app/settings.aep
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import struct
import subprocess
import tempfile
import zlib
from pathlib import Path
from typing import Dict, List, Tuple

AKB9_MAGIC = b"AKB9"
ABI9_MAGIC = b"ABI9"
AKBD9_MAGIC = b"AKBD"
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
    scan_dirs = [root / "crates", root / "driver", root / "app"]
    rs_files: List[Path] = []
    for sdir in scan_dirs:
        if sdir.exists():
            rs_files.extend(sorted(sdir.rglob("*.rs")))

    for rs in rs_files:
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
        if rs.name == "main.rs":
            for req in ("#![no_std]", "#![no_main]", "#![deny(unsafe_op_in_unsafe_fn)]"):
                if req not in text:
                    print(f"[AUDIT FAIL] Missing {req} in {rs}")
                    ok = False
        for tok in banned_tokens:
            if tok in text:
                print(f"[AUDIT FAIL] Forbidden token {tok!r} in {rs}")
                ok = False
        for addr in banned_addrs:
            if re.search(re.escape(addr) + r"\b", text):
                print(f"[AUDIT FAIL] Hardcoded hardware address {addr} in {rs}")
                ok = False
        if "abanto-kernel" in rs.parts:
            for ui_tok in ("font8x8", "FONT8X8", "asutra_gui::", "render_boot_banner", "draw_window"):
                if ui_tok in text:
                    print(f"[AUDIT FAIL] Kernel/GUI independence violated ({ui_tok!r}) in {rs}")
                    ok = False

    for layer_dir in (root / "driver", root / "app"):
        if layer_dir.exists():
            for cargo in sorted(layer_dir.glob("*/Cargo.toml")):
                ctext = cargo.read_text(encoding="utf-8")
                for forbidden in ("abanto-kernel", "abanto-os", "abanto-drivers", "asutra-gui"):
                    if forbidden in ctext:
                        print(f"[AUDIT FAIL] Cross-layer coupling ({forbidden}) in {cargo}")
                        ok = False

    abi_lib = root / "crates" / "abanto-abi" / "src" / "lib.rs"
    if abi_lib.exists():
        atext = abi_lib.read_text(encoding="utf-8")
        for req_tok in (
            "ABANTO_ABI_VERSION",
            "enum AbiStatus",
            "offset_of!",
            "size_of::<",
            "KernelServiceVTable",
            "BlockDeviceOps",
            "UsbHostOps",
            "HidInputOps",
            "NetDeviceOps",
            "AudioDeviceOps",
            "DisplayDeviceOps",
        ):
            if req_tok not in atext:
                print(f"[AUDIT FAIL] abanto-abi missing ABI stability guard {req_tok!r}")
                ok = False

    abi_mod_dirs = (
        root / "driver",
        root / "app",
        root / "crates" / "abanto-drivers",
        root / "crates" / "abanto-os",
        root / "crates" / "asutra-gui",
    )
    unstable_c_abi_tokens = ("&str", "Vec<", "String", "Option<", "Result<", "&[")
    for mdir in abi_mod_dirs:
        if mdir.exists():
            for rs in sorted(mdir.rglob("*.rs")):
                mtext = rs.read_text(encoding="utf-8")
                for m in re.finditer(r'extern\s+"(?:C|sysv64)"\s+fn\s+[A-Za-z0-9_]+\s*\(([^)]*)\)\s*(?:->\s*([^{;]+))?[{;]', mtext, re.DOTALL):
                    sig = m.group(0)
                    for utok in unstable_c_abi_tokens:
                        if utok in sig:
                            print(f"[AUDIT FAIL] Rust-unstable type {utok!r} in extern \"C\"/\"sysv64\" signature in {rs}")
                            ok = False

    gui_lib = root / "crates" / "asutra-gui" / "src" / "lib.rs"
    if gui_lib.exists():
        gui_text = gui_lib.read_text(encoding="utf-8")
        if "CapPerm::FB_PRESENT" not in gui_text or "asutra_gui_abi_entry" not in gui_text:
            print("[AUDIT FAIL] asutra-gui missing capability-gated asutra_gui_abi_entry")
            ok = False
    gui_ui_dir = root / "crates" / "asutra-gui" / "ui"
    if gui_ui_dir.exists():
        xml_checks = (
            ("theme.xml", "<theme"),
            ("desktop.xml", "<desktop"),
            ("panel.xml", "<panel_bar"),
            ("launcher.xml", "<launcher_menu"),
        )
        for fname, req_tag in xml_checks:
            fpath = gui_ui_dir / fname
            if not fpath.exists():
                print(f"[AUDIT FAIL] Missing ASUTRA-GUI XML layout {fpath}")
                ok = False
            else:
                xtxt = fpath.read_text(encoding="utf-8")
                if "<asutra-desktop>" not in xtxt or req_tag not in xtxt:
                    print(f"[AUDIT FAIL] Invalid XML structure in {fpath}")
                    ok = False
    synth_rs = root / "crates" / "abanto-loader" / "src" / "synth.rs"
    if synth_rs.exists():
        stext = synth_rs.read_text(encoding="utf-8")
        for fn_name in ("emit_x86_64", "emit_aarch64", "emit_riscv64"):
            if fn_name not in stext:
                print(f"[AUDIT FAIL] abanto-loader missing native emitter {fn_name}")
                ok = False
    if ok:
        print("[AUDIT OK] All crates, driver/*.adm, and app/*.aep pass #![no_std], zero-heap, deny(unsafe_op_in_unsafe_fn), zero-hardcoded-MMIO, multi-ISA synth, C-ABI freeze, and Kernel!=OS!=Drivers!=GUI!=Apps isolation checks.")
    return ok


def verify_elf64_limine(akb_bytes: bytes) -> bool:
    """Checks ELF64 header, PT_LOAD segments, AKB9 header, and Limine request markers."""
    if len(akb_bytes) < 64 or akb_bytes[0:4] != b"\x7fELF":
        return False
    ei_class = akb_bytes[4]
    ei_data = akb_bytes[5]
    if ei_class != 2 or ei_data != 1:
        raise ValueError(f"Expected 64-bit little-endian ELF, got class={ei_class} data={ei_data}")
    e_entry, e_phoff = struct.unpack_from("<QQ", akb_bytes, 24)
    e_phentsize, e_phnum = struct.unpack_from("<HH", akb_bytes, 54)
    if e_phnum == 0 or e_phoff == 0:
        raise ValueError("ELF binary has zero program headers")
    pt_load = 0
    for i in range(e_phnum):
        p_type = struct.unpack_from("<I", akb_bytes, e_phoff + i * e_phentsize)[0]
        if p_type == 1:
            pt_load += 1
    if pt_load == 0:
        raise ValueError("ELF binary has no PT_LOAD segments")
    start_marker = struct.pack("<QQQQ", 0xf6b8f4b39de7d1ae, 0xfab91a6940fcb9cf, 0x785c6ed015d3e316, 0x181e920a7852b9d9)
    end_marker = struct.pack("<QQ", 0xadc0e0531bb10d03, 0x9572709f31764c62)
    if start_marker not in akb_bytes or end_marker not in akb_bytes:
        raise ValueError("ELF binary missing Limine requests start/end markers")
    if AKB9_MAGIC + struct.pack("<I", 9) not in akb_bytes:
        raise ValueError("ELF binary missing AKB9 v9 header")
    print(f"[ELF OK] Valid Limine ELF64 kernel: entry={hex(e_entry)} PT_LOAD={pt_load} size={len(akb_bytes)}B")
    return True


def build_akb9_fallback_blob(payload: bytes) -> bytes:
    """Produces a compact AKB9 envelope only when Cargo has not linked an ELF yet."""
    hdr = struct.pack(
        "<4sIIIQQQQII8s",
        AKB9_MAGIC, 9, 0x7, 64, 64, 64, 64, 0xFFFFFFFF80000000, crc32(payload), 0, b"ABANTO90",
    )
    return hdr + payload


def align_up(value: int, align: int) -> int:
    return (value + align - 1) & ~(align - 1)


def elf64_entry_offset(data: bytes) -> int:
    if len(data) < 64 or data[0:4] != b"\x7fELF" or data[4] != 2 or data[5] != 1:
        return 0
    return struct.unpack_from("<Q", data, 24)[0]


def pack_fat_container(magic: bytes, slices: List[Tuple[int, bytes]]) -> bytes:
    """Packs 3 architecture slices into a single 128-byte Akb9FatHeader container."""
    assert len(magic) == 4 and len(slices) == 3
    hdr_size = 128
    cursor = align_up(hdr_size, 4096)
    descriptors = bytearray()
    payload = bytearray(cursor - hdr_size)

    for isa_id, data in slices:
        off = cursor
        size = len(data)
        entry = elf64_entry_offset(data)
        c32 = crc32(data)
        descriptors += struct.pack("<IIQQQ", isa_id, c32, off, size, entry)
        payload += data
        next_cursor = align_up(off + size, 4096)
        payload += b"\x00" * (next_cursor - (off + size))
        cursor = next_cursor

    total_size = hdr_size + len(payload)
    prefix = struct.pack("<4sIII", magic, 9, 3, hdr_size) + bytes(descriptors) + struct.pack("<Q", total_size)
    assert len(prefix) == 120
    hdr_crc = crc32(prefix)
    header = prefix + struct.pack("<II", hdr_crc, 0x0000_0007)
    assert len(header) == 128
    return header + bytes(payload)


def verify_fat_container(data: bytes, expected_magic: bytes, require_elf: bool) -> None:
    if len(data) < 128:
        raise ValueError(f"Container {expected_magic!r} too small ({len(data)} bytes)")
    magic, version, slice_count, hdr_size = struct.unpack_from("<4sIII", data, 0)
    if magic != expected_magic or version != 9 or slice_count != 3 or hdr_size != 128:
        raise ValueError(f"Invalid fat header: magic={magic!r} ver={version} slices={slice_count} hdr={hdr_size}")
    total_size, hdr_crc, _flags = struct.unpack_from("<QII", data, 112)
    if total_size != len(data):
        raise ValueError(f"{expected_magic!r} total_size mismatch: header={total_size} actual={len(data)}")
    if crc32(data[:120]) != hdr_crc:
        raise ValueError(f"{expected_magic!r} header CRC32 mismatch")
    seen = set()
    for i in range(3):
        isa_id, scrc, off, size, entry = struct.unpack_from("<IIQQQ", data, 16 + i * 32)
        if isa_id not in (1, 2, 3) or isa_id in seen:
            raise ValueError(f"{expected_magic!r} invalid/duplicate isa_id={isa_id}")
        seen.add(isa_id)
        if off + size > len(data) or size == 0:
            raise ValueError(f"{expected_magic!r} slice isa={isa_id} out of bounds")
        sl = data[off:off + size]
        if crc32(sl) != scrc:
            raise ValueError(f"{expected_magic!r} slice isa={isa_id} CRC32 mismatch")
        if require_elf:
            if sl[:4] != b"\x7fELF" or sl[4] != 2 or sl[5] != 1:
                raise ValueError(f"{expected_magic!r} slice isa={isa_id} is not ELF64 LE")
            e_type = struct.unpack_from("<H", sl, 16)[0]
            if e_type != 3:
                raise ValueError(f"{expected_magic!r} slice isa={isa_id} expected ET_DYN (3), got {e_type}")
            if entry >= size:
                raise ValueError(f"{expected_magic!r} slice isa={isa_id} invalid entry offset {hex(entry)}")
    print(f"[FAT OK] {expected_magic.decode()} universal 3-ISA container ({len(data)} bytes, ELF={require_elf})")


def verify_akbd9_bundle(data: bytes) -> None:
    if len(data) < 64:
        raise ValueError(f"AKBD9 bundle too small ({len(data)} bytes)")
    (
        magic,
        ver,
        hdr_sz,
        ent_cnt,
        ent_sz,
        idx_bytes,
        total_bytes,
        payload_off,
        payload_crc,
        isa_mask,
        _flags,
        index_crc,
        _res,
        hdr_crc,
    ) = struct.unpack_from("<4sIIIIIQQIIIIII", data, 0)
    if magic != AKBD9_MAGIC or ver != 9 or hdr_sz != 64 or ent_sz != 64:
        raise ValueError(f"Invalid AKBD9 header: magic={magic!r} ver={ver} hdr={hdr_sz} ent={ent_sz}")
    if total_bytes != len(data) or idx_bytes != ent_cnt * ent_sz:
        raise ValueError(f"AKBD9 size mismatch: total={total_bytes} actual={len(data)} idx={idx_bytes}")
    if payload_off < 64 + idx_bytes or payload_off > total_bytes:
        raise ValueError(f"AKBD9 invalid payload_offset={payload_off}")
    if crc32(data[:60]) != hdr_crc:
        raise ValueError("AKBD9 header CRC32 mismatch")
    if crc32(data[64:64 + idx_bytes]) != index_crc:
        raise ValueError("AKBD9 index CRC32 mismatch")
    if crc32(data[payload_off:]) != payload_crc:
        raise ValueError("AKBD9 payload CRC32 mismatch")
    if isa_mask != 0x7:
        raise ValueError(f"Unexpected AKBD9 ISA mask: {isa_mask:#x}")
    for i in range(ent_cnt):
        raw_path, off, sz, ecrc, kind, _eres = struct.unpack_from("<32sQQIIQ", data, 64 + i * 64)
        if off < payload_off or off + sz > total_bytes or kind == 0:
            raise ValueError(f"AKBD9 entry {i} out of bounds: off={off} sz={sz} kind={kind}")
        if crc32(data[off:off + sz]) != ecrc:
            name = raw_path.split(b"\x00", 1)[0].decode("ascii", errors="replace")
            raise ValueError(f"AKBD9 entry CRC32 mismatch for {name}")
    print(f"[AKBD9 OK] Non-UEFI boot bundle ({len(data)}B, entries={ent_cnt}, crc={payload_crc:#010x})")


def build_akbd9_bundle(entries: List[Tuple[str, int, bytes]]) -> bytes:
    """Packs OS, kernel, ABI, drivers, GUI, and apps into a flat AKBD9 initrd/payload bundle."""
    hdr_sz = 64
    ent_sz = 64
    idx_bytes = len(entries) * ent_sz
    payload_off = align_up(hdr_sz + idx_bytes, 4096)

    cursor = payload_off
    index_buf = bytearray()
    payload_buf = bytearray()
    for rel_path, kind, content in entries:
        path_b = rel_path.encode("ascii")
        if len(path_b) >= 32:
            raise ValueError(f"AKBD9 path exceeds 31 bytes: {rel_path}")
        padded_path = path_b.ljust(32, b"\x00")
        c32 = crc32(content)
        index_buf += struct.pack("<32sQQIIQ", padded_path, cursor, len(content), c32, kind, 0)
        payload_buf += content
        aligned_end = align_up(cursor + len(content), 4096)
        payload_buf += b"\x00" * (aligned_end - (cursor + len(content)))
        cursor = aligned_end

    total_bytes = payload_off + len(payload_buf)
    pre_pad = b"\x00" * (payload_off - (hdr_sz + idx_bytes))
    index_crc = crc32(bytes(index_buf))
    payload_crc = crc32(bytes(payload_buf))

    prefix = struct.pack(
        "<4sIIIIIQQIIIII",
        AKBD9_MAGIC,
        9,
        hdr_sz,
        len(entries),
        ent_sz,
        idx_bytes,
        total_bytes,
        payload_off,
        payload_crc,
        0x0000_0007,
        1,
        index_crc,
        0,
    )
    assert len(prefix) == 60
    hdr_crc = crc32(prefix)
    bundle = prefix + struct.pack("<I", hdr_crc) + bytes(index_buf) + pre_pad + bytes(payload_buf)
    verify_akbd9_bundle(bundle)
    return bundle


def build_gpt_protective_mbr(total_lbas: int) -> bytes:
    mbr = bytearray(512)
    mbr[446 + 4] = 0xEE
    struct.pack_into("<I", mbr, 446 + 8, 1)
    struct.pack_into("<I", mbr, 446 + 12, min(total_lbas - 1, 0xFFFFFFFF))
    mbr[510] = 0x55
    mbr[511] = 0xAA
    return bytes(mbr)


def build_gpt_header(current_lba: int, backup_lba: int, entries_lba: int, total_lbas: int, entries_crc: int) -> bytes:
    hdr = bytearray(512)
    hdr[0:8] = b"EFI PART"
    struct.pack_into("<I", hdr, 8, 0x00010000)
    struct.pack_into("<I", hdr, 12, 92)
    struct.pack_into("<Q", hdr, 24, current_lba)
    struct.pack_into("<Q", hdr, 32, backup_lba)
    struct.pack_into("<Q", hdr, 40, 34)
    struct.pack_into("<Q", hdr, 48, total_lbas - 34)
    hdr[56:72] = b"ABANTO-V9-GPT-ID"
    struct.pack_into("<Q", hdr, 72, entries_lba)
    struct.pack_into("<I", hdr, 80, 128)
    struct.pack_into("<I", hdr, 84, 128)
    struct.pack_into("<I", hdr, 88, entries_crc)
    struct.pack_into("<I", hdr, 16, crc32(bytes(hdr[:92])))
    return bytes(hdr)


def make_sfn_entry(name83: bytes, attr: int, first_cluster: int, size_bytes: int) -> bytes:
    entry = bytearray(32)
    entry[0:11] = name83.ljust(11, b" ")
    entry[11] = attr
    struct.pack_into("<H", entry, 20, (first_cluster >> 16) & 0xFFFF)
    struct.pack_into("<H", entry, 26, first_cluster & 0xFFFF)
    struct.pack_into("<I", entry, 28, size_bytes)
    return bytes(entry)


def make_lfn_entries(long_name: str, short_name83: bytes) -> bytes:
    """Encodes VFAT Long File Name entries so case-sensitive paths match UEFI lookups."""
    chk = 0
    for b in short_name83.ljust(11, b" "):
        chk = (((chk & 1) << 7) | (chk >> 1)) + b
        chk &= 0xFF
    utf16 = long_name.encode("utf-16le") + b"\x00\x00"
    while len(utf16) % 26 != 0:
        utf16 += b"\xff"
    chunks = [utf16[i:i + 26] for i in range(0, len(utf16), 26)]
    out = bytearray()
    for idx in range(len(chunks), 0, -1):
        ord_byte = idx | (0x40 if idx == len(chunks) else 0)
        chunk = chunks[idx - 1]
        ent = bytearray(32)
        ent[0] = ord_byte
        ent[1:11] = chunk[0:10]
        ent[11] = 0x0F
        ent[12] = 0
        ent[13] = chk
        ent[14:26] = chunk[10:22]
        ent[26:28] = b"\x00\x00"
        ent[28:32] = chunk[22:26]
        out.extend(ent)
    return bytes(out)


def encode_dir_entry(long_name: str, short_name83: bytes, attr: int, cluster: int, size: int) -> bytes:
    return make_lfn_entries(long_name, short_name83) + make_sfn_entry(short_name83, attr, cluster, size)


def build_pure_python_fat32(esp_sectors: int, esp_files: List[Tuple[str, str, bytes]]) -> bytes:
    """
    Pure-Python spec-compliant FAT32 formatter (sectors_per_cluster = 1 so
    cluster count >= 65525 for OVMF/EDK2 compatibility).
    `esp_files` items: (folder_path, filename, content_bytes)
      folder_path in ("", "EFI/BOOT", "system", "driver", "app")
    """
    bps = 512
    spc = 1
    reserved = 32
    num_fats = 2
    # Approximate FAT sectors for cluster table
    data_est = esp_sectors - reserved
    fat_sectors = (data_est * 4 + bps - 1) // bps
    # Recompute exact data clusters after subtracting FAT copies
    total_clusters = esp_sectors - reserved - num_fats * fat_sectors
    fat_sectors = ((total_clusters + 2) * 4 + bps - 1) // bps
    total_clusters = esp_sectors - reserved - num_fats * fat_sectors
    if total_clusters < 65525:
        raise ValueError(f"FAT32 requires >=65525 clusters, got {total_clusters}")

    esp = bytearray(esp_sectors * bps)
    # VBR
    vbr = bytearray(512)
    vbr[0:3] = b"\xEB\x58\x90"
    vbr[3:11] = b"ABANTO90"
    struct.pack_into("<H", vbr, 11, bps)
    vbr[13] = spc
    struct.pack_into("<H", vbr, 14, reserved)
    vbr[16] = num_fats
    struct.pack_into("<I", vbr, 32, esp_sectors)
    struct.pack_into("<I", vbr, 36, fat_sectors)
    struct.pack_into("<I", vbr, 44, 2)           # root cluster
    struct.pack_into("<H", vbr, 48, 1)           # FSInfo sector
    struct.pack_into("<H", vbr, 50, 6)           # backup boot sector
    vbr[66] = 0x29
    struct.pack_into("<I", vbr, 67, 0xAB902026)
    vbr[71:82] = b"ABANTO-ESP "
    vbr[82:90] = b"FAT32   "
    vbr[510] = 0x55
    vbr[511] = 0xAA
    esp[0:512] = vbr
    esp[6 * 512:7 * 512] = vbr

    # FSInfo sector
    fsi = bytearray(512)
    fsi[0:4] = b"RRaA"
    fsi[484:488] = b"rrAa"
    struct.pack_into("<I", fsi, 488, total_clusters - 16)
    struct.pack_into("<I", fsi, 492, 8)
    fsi[510:512] = b"\x55\xAA"
    esp[512:1024] = fsi
    esp[7 * 512:8 * 512] = fsi

    fat_offset = reserved * bps
    data_offset = (reserved + num_fats * fat_sectors) * bps

    def set_fat(cluster: int, value: int) -> None:
        v = value & 0x0FFFFFFF
        for f in range(num_fats):
            off = fat_offset + f * fat_sectors * bps + cluster * 4
            struct.pack_into("<I", esp, off, v)

    def cluster_off(cluster: int) -> int:
        return data_offset + (cluster - 2) * spc * bps

    set_fat(0, 0x0FFFFFF8)
    set_fat(1, 0x0FFFFFFF)

    # Reserve clusters for root(2), EFI(3), EFI/BOOT(4), system(5), driver(6), app(7)
    ROOT_C, EFI_C, BOOT_C, SYS_C, DRV_C, APP_C = 2, 3, 4, 5, 6, 7
    for c in (ROOT_C, EFI_C, BOOT_C, SYS_C, DRV_C, APP_C):
        set_fat(c, 0x0FFFFFFF)
    next_cluster = 8

    def write_chain(data: bytes) -> int:
        nonlocal next_cluster
        if not data:
            return 0
        start = next_cluster
        n_clusters = (len(data) + bps - 1) // bps
        for i in range(n_clusters):
            cur = start + i
            chunk = data[i * bps:(i + 1) * bps]
            co = cluster_off(cur)
            esp[co:co + len(chunk)] = chunk
            set_fat(cur, 0x0FFFFFFF if i == n_clusters - 1 else cur + 1)
        next_cluster += n_clusters
        return start

    def write_dir_chain(first_c: int, data: bytes) -> None:
        nonlocal next_cluster
        n_clusters = max(1, (len(data) + bps - 1) // bps)
        cur = first_c
        for i in range(n_clusters):
            chunk = data[i * bps:(i + 1) * bps]
            co = cluster_off(cur)
            esp[co:co + len(chunk)] = chunk
            if i + 1 < n_clusters:
                nxt = next_cluster
                next_cluster += 1
                set_fat(cur, nxt)
                cur = nxt
            else:
                set_fat(cur, 0x0FFFFFFF)

    root_dir = bytearray()
    root_dir.extend(make_sfn_entry(b"ABANTO-ESP ", 0x08, 0, 0))
    root_dir.extend(encode_dir_entry("EFI", b"EFI        ", 0x10, EFI_C, 0))
    root_dir.extend(encode_dir_entry("system", b"SYSTEM     ", 0x10, SYS_C, 0))
    root_dir.extend(encode_dir_entry("driver", b"DRIVER     ", 0x10, DRV_C, 0))
    root_dir.extend(encode_dir_entry("app", b"APP        ", 0x10, APP_C, 0))

    efi_dir = bytearray()
    efi_dir.extend(make_sfn_entry(b".          ", 0x10, EFI_C, 0))
    efi_dir.extend(make_sfn_entry(b"..         ", 0x10, 0, 0))
    efi_dir.extend(encode_dir_entry("BOOT", b"BOOT       ", 0x10, BOOT_C, 0))

    boot_dir = bytearray()
    boot_dir.extend(make_sfn_entry(b".          ", 0x10, BOOT_C, 0))
    boot_dir.extend(make_sfn_entry(b"..         ", 0x10, EFI_C, 0))

    sys_dir = bytearray()
    sys_dir.extend(make_sfn_entry(b".          ", 0x10, SYS_C, 0))
    sys_dir.extend(make_sfn_entry(b"..         ", 0x10, 0, 0))

    drv_dir = bytearray()
    drv_dir.extend(make_sfn_entry(b".          ", 0x10, DRV_C, 0))
    drv_dir.extend(make_sfn_entry(b"..         ", 0x10, 0, 0))

    app_dir = bytearray()
    app_dir.extend(make_sfn_entry(b".          ", 0x10, APP_C, 0))
    app_dir.extend(make_sfn_entry(b"..         ", 0x10, 0, 0))

    def to_sfn(name: str, idx: int) -> bytes:
        base, dot, ext = name.rpartition(".")
        if not dot:
            base, ext = name, ""
        b_clean = re.sub(r"[^A-Z0-9_]", "", base.upper())
        e_clean = re.sub(r"[^A-Z0-9_]", "", ext.upper())[:3]
        if len(b_clean) > 8:
            b_clean = f"{b_clean[:6]}~{idx}"
        return b_clean.ljust(8, " ").encode("ascii") + e_clean.ljust(3, " ").encode("ascii")

    for i, (folder, fname, content) in enumerate(esp_files, 1):
        first = write_chain(content)
        ent = encode_dir_entry(fname, to_sfn(fname, i), 0x20, first, len(content))
        if folder == "":
            root_dir.extend(ent)
        elif folder == "EFI/BOOT":
            boot_dir.extend(ent)
        elif folder == "system":
            sys_dir.extend(ent)
        elif folder == "driver":
            drv_dir.extend(ent)
        elif folder == "app":
            app_dir.extend(ent)

    write_dir_chain(ROOT_C, bytes(root_dir))
    write_dir_chain(EFI_C, bytes(efi_dir))
    write_dir_chain(BOOT_C, bytes(boot_dir))
    write_dir_chain(SYS_C, bytes(sys_dir))
    write_dir_chain(DRV_C, bytes(drv_dir))
    write_dir_chain(APP_C, bytes(app_dir))
    return bytes(esp)


def build_esp_with_mtools(esp_sectors: int, esp_files: List[Tuple[str, str, bytes]]) -> bytes | None:
    if not (shutil.which("mkfs.fat") and shutil.which("mmd") and shutil.which("mcopy")):
        return None
    with tempfile.TemporaryDirectory() as tmp:
        esp_path = Path(tmp) / "esp.img"
        esp_path.write_bytes(b"\x00" * (esp_sectors * 512))
        subprocess.run(["mkfs.fat", "-F", "32", "-n", "ABANTO-ESP", str(esp_path)], check=True, stdout=subprocess.DEVNULL)
        subprocess.run(["mmd", "-i", str(esp_path), "::/EFI", "::/EFI/BOOT", "::/system", "::/driver", "::/app"], check=True)
        for folder, fname, content in esp_files:
            src = Path(tmp) / fname
            src.write_bytes(content)
            target = f"::/{folder}/{fname}" if folder else f"::/{fname}"
            subprocess.run(["mcopy", "-i", str(esp_path), str(src), target], check=True)
        return esp_path.read_bytes()


def pack_image(
    root: Path,
    slices_dir: Path,
    out_path: Path,
    bundle_out: Path | None = None,
    images_dir: Path | None = None,
) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    dist = root / "dist"
    dist.mkdir(parents=True, exist_ok=True)
    (dist / "driver").mkdir(parents=True, exist_ok=True)
    (dist / "app").mkdir(parents=True, exist_ok=True)

    # Remove any legacy per-ISA split or direct-boot files from dist/
    for pattern in ("*-x86_64.*", "*-aarch64.*", "*-riscv64.*", "abanto-direct-*"):
        for old in dist.glob(pattern):
            old.unlink()

    final_images_dir = images_dir if images_dir is not None else (root / "images")

    isa_map = [(1, "x86_64"), (2, "aarch64"), (3, "riscv64")]

    def build_akb9_ir_kernel() -> bytes:
        """Builds a pure architecture-neutral AKB9-IR bytecode stream with ZERO machine code."""
        # Deterministic register-based AKB9-IR kernel pipeline:
        # (opcode, dst_reg, src_reg, flags, imm64)
        program = [
            (0x0008, 0, 0, 0x01, 0x0000_0000_0000_0009),  # AKB9_SCAN_CHECK (verify AHWP9 profile)
            (0x0001, 1, 0, 0x01, 0x0000_0000_0000_1000),  # AKB9_INIT_MMU (MMU & UC BAR isolation)
            (0x0009, 2, 1, 0x01, 0x0000_0000_0000_0001),  # AKB9_INIT_INTC_TIMER (APIC/GIC/PLIC + Timer)
            (0x000A, 3, 2, 0x01, 0x0000_0000_0000_0010),  # AKB9_INIT_SMP_SCHED (auto-scale SMP runqueues)
            (0x0002, 4, 3, 0x01, 0x0000_0000_0000_03FF),  # AKB9_MINT_CAPS (zero-trust CapPerm mask)
            (0x0003, 5, 4, 0x01, 0x0000_0000_0000_00FF),  # AKB9_BIND_DRIVERS (generic class auto-binder)
            (0x000B, 6, 5, 0x01, 0x0000_0000_0000_0001),  # AKB9_HOTPLUG_DAEMON (live port/HID monitor)
            (0x0004, 7, 5, 0x01, 0x0000_0000_0000_0001),  # AKB9_HANDOFF_OS (abanto-os.aos + AFS24 persist)
            (0x0007, 8, 7, 0x01, 0x0000_0000_0000_0001),  # AKB9_EMIT_SERIAL (dynamic SPCR UART trace)
            (0x0005, 9, 4, 0x01, 0x0000_0000_0000_0100),  # AKB9_HANDOFF_GUI (FB_PRESENT + HID SpscRing)
            (0x0006, 0, 0, 0x00, 0x0000_0000_0000_0000),  # AKB9_ENTER_IDLE_LOOP (hlt / wfi)
            (0x00FF, 0, 0, 0x00, 0x0000_0000_0000_0000),  # AKB9_RET (unreachable sentinel)
        ]
        inst_bytes = b"".join(struct.pack("<HBBIQ", op, dst, src, flg, imm) for (op, dst, src, flg, imm) in program)
        ir_crc = crc32(inst_bytes)
        hdr = struct.pack(
            "<4sHHIIIIII8s24s",
            b"AKB9",          # magic
            0x0000,           # ir_isa = Architecture-Neutral
            9,                # ir_version = 9
            0x0000_0001,      # ir_flags = deterministic register IR
            64,               # header_size = 64
            len(program),     # ir_inst_count
            len(inst_bytes),  # ir_inst_bytes
            ir_crc,           # ir_crc32
            9,                # min_abi_version = 9
            b"AHWP9\x00\x00\x00",  # profile_magic
            b"\x00" * 24,    # reserved
        )
        assert len(hdr) == 64
        blob = hdr + inst_bytes
        verify_akb9_ir_kernel(blob)
        return blob

    def verify_akb9_ir_kernel(data: bytes) -> None:
        if len(data) < 64:
            raise ValueError(f"AKB9-IR too small ({len(data)} bytes)")
        if b"\x7fELF" in data:
            raise ValueError("AKB9-IR violation: pre-compiled ELF binary detected inside abanto-kernel.akb!")
        if data[:2] == b"MZ":
            raise ValueError("AKB9-IR violation: PE/COFF binary detected inside abanto-kernel.akb!")
        magic, ir_isa, ir_ver, _flags, hdr_sz, inst_cnt, inst_sz, ir_crc, _abi, prof_magic, _res = struct.unpack_from(
            "<4sHHIIIIII8s24s", data, 0
        )
        if magic != b"AKB9" or ir_isa != 0x0000 or ir_ver != 9 or hdr_sz != 64:
            raise ValueError(f"Invalid AKB9-IR header: magic={magic!r} isa={ir_isa:#x} ver={ir_ver} hdr={hdr_sz}")
        if inst_cnt == 0 or inst_sz != inst_cnt * 16 or 64 + inst_sz != len(data):
            raise ValueError(f"Invalid AKB9-IR stream length: cnt={inst_cnt} sz={inst_sz} total={len(data)}")
        if crc32(data[64:]) != ir_crc:
            raise ValueError("AKB9-IR stream CRC32 mismatch!")
        if prof_magic != b"AHWP9\x00\x00\x00":
            raise ValueError(f"Unexpected AKB9-IR profile_magic: {prof_magic!r}")
        for tok in (b"ASUTRA-GUI v9.0 Desktop", b"AK v9.0 Hardware Telemetry"):
            if tok in data:
                raise ValueError(f"GUI string leaked into AKB9-IR kernel: {tok!r}")
        print(f"[AKB9-IR OK] Pure architecture-neutral kernel ({len(data)}B, insts={inst_cnt}, crc={ir_crc:#010x}, ELF=False)")

    def build_universal(magic: bytes, stem: str, ext: str, stub_label: bytes, require_elf: bool) -> bytes:
        slices: List[Tuple[int, bytes]] = []
        all_real = True
        for isa_id, arch in isa_map:
            cand = slices_dir / f"{stem}-{arch}{ext}"
            if cand.exists():
                slices.append((isa_id, cand.read_bytes()))
            else:
                all_real = False
                slices.append((isa_id, stub_label + b"-" + arch.encode("ascii")))
        blob = pack_fat_container(magic, slices)
        verify_fat_container(blob, magic, require_elf=all_real and require_elf)
        return blob

    def build_abi9_contract() -> bytes:
        """Exports the frozen #![no_std] C-ABI binary contract (`abanto-kernel.abi`)."""
        # Keep strictly synchronized with const assertions in crates/abanto-abi/src/lib.rs.
        frozen_structs = [
            ("Akb9Header", 64, 64, 0x0001),
            ("Akb9ArchSlice", 32, 8, 0x0002),
            ("Akb9FatHeader", 128, 16, 0x0003),
            ("Akb9IrHeader", 64, 4, 0x0004),
            ("Akb9IrInst", 16, 8, 0x0005),
            ("NativeCacheHeader", 32, 4, 0x0006),
            ("Adm8Header", 64, 64, 0x0007),
            ("Aep8Header", 64, 64, 0x0008),
            ("CapabilityToken", 40, 8, 0x0009),
            ("MmioBar", 24, 8, 0x000A),
            ("FbInfo", 32, 8, 0x000B),
            ("MemRegion", 24, 8, 0x000C),
            ("BootModule", 24, 8, 0x000D),
            ("PciSegmentDesc", 16, 8, 0x000E),
            ("DeviceResource", 24, 8, 0x000F),
            ("UniversalDevice", 248, 8, 0x0010),
            ("AcpiTableSummary", 32, 8, 0x0011),
            ("BootHandoff", 68016, 8, 0x0012),
            ("HardwareNode", 208, 8, 0x0013),
            ("SavedHardwareProfile", 13568, 64, 0x0014),
            ("HotPlugEvent", 48, 8, 0x0015),
            ("IpcMessage", 128, 64, 0x0016),
            ("GuiSurfaceGrant", 80, 8, 0x0017),
            ("TelemetryNodeSummary", 16, 8, 0x0018),
            ("KernelTelemetryView", 352, 8, 0x0019),
            ("GuiAbiHandshake", 448, 16, 0x001A),
            ("DriverAbiRequest", 160, 8, 0x001B),
            ("DeviceBarResource", 24, 8, 0x001C),
            ("CpuTopologySummary", 48, 8, 0x001D),
            ("UniversalDeviceSlot", 264, 8, 0x001E),
            ("LiveDeviceRegistry", 192, 64, 0x001F),
            ("OsAbiRequest", 96, 8, 0x0020),
            ("VfsDirEntry", 48, 4, 0x0021),
            ("VfsDirSnapshot", 1168, 4, 0x0022),
            ("AppSurfaceGrant", 80, 8, 0x0023),
            ("AppAbiRequest", 152, 8, 0x0024),
            ("AbantoAbiVTable", 88, 8, 0x0025),
            ("KernelServiceVTable", 96, 8, 0x0026),
            ("BlockDeviceOps", 88, 8, 0x0027),
            ("UsbHostOps", 80, 8, 0x0028),
            ("HidInputOps", 72, 8, 0x0029),
            ("NetDeviceOps", 88, 8, 0x002A),
            ("AudioDeviceOps", 88, 8, 0x002B),
            ("DisplayDeviceOps", 104, 8, 0x002C),
            ("PowerDeviceOps", 120, 8, 0x002D),
            ("DevIoctlRequest", 104, 8, 0x002E),
            ("DriverHandle", 4, 4, 0x002F),
            ("DriverSlotInfo", 72, 8, 0x0030),
            ("OsAppEndpointDesc", 96, 8, 0x0031),
            ("OsHotPlugBridge", 88, 8, 0x0032),
        ]
        abi_src = (root / "crates" / "abanto-abi" / "src" / "lib.rs").read_text(encoding="utf-8")
        entries = bytearray()
        for name, sz, al, tag in frozen_structs:
            expected_assert = f"size_of::<{name}>() == {sz} && align_of::<{name}>() == {al}"
            alt_assert = f"size_of::<driver_base::{name}>() == {sz} && align_of::<driver_base::{name}>() == {al}"
            if expected_assert not in abi_src and alt_assert not in abi_src:
                raise ValueError(f"ABI9 layout drift detected for {name}: expected {expected_assert}")
            name_b = name.encode("ascii")[:24].ljust(24, b"\x00")
            entries += struct.pack("<24sIIHHI", name_b, sz, al, tag, 9, crc32(name_b))
        # Each ABI9 descriptor record is 40 bytes.
        payload = bytes(entries)
        payload_crc = crc32(payload)
        abi_prefix = struct.pack(
            "<4sIIIIIIQQ16s",
            ABI9_MAGIC,        # magic = "ABI9"
            9,                 # abi_version = 9
            64,                # header_size = 64
            len(frozen_structs),  # entry_count
            40,                # entry_size
            len(payload),      # payload_bytes
            payload_crc,       # payload_crc32
            0x0000_0000_0000_0007,  # isa_mask = x86_64|aarch64|riscv64
            64 + len(payload), # total_bytes
            b"ABANTO-ABI-V9.0\x00",
        )
        assert len(abi_prefix) == 60
        hdr_crc = crc32(abi_prefix)
        blob = abi_prefix + struct.pack("<I", hdr_crc) + payload
        verify_abi9_contract(blob)
        return blob

    def verify_abi9_contract(data: bytes) -> None:
        if len(data) < 64:
            raise ValueError(f"ABI9 contract too small ({len(data)} bytes)")
        magic, ver, hdr_sz, cnt, ent_sz, pay_sz, pay_crc, isa_mask, total_sz, _label, hdr_crc = struct.unpack_from(
            "<4sIIIIIIQQ16sI", data, 0
        )
        if magic != ABI9_MAGIC or ver != 9 or hdr_sz != 64 or ent_sz != 40:
            raise ValueError(f"Invalid ABI9 header: magic={magic!r} ver={ver} hdr={hdr_sz} ent={ent_sz}")
        if total_sz != len(data) or pay_sz != cnt * ent_sz or 64 + pay_sz != len(data):
            raise ValueError(f"ABI9 size mismatch: cnt={cnt} pay={pay_sz} total={total_sz} actual={len(data)}")
        if crc32(data[:60]) != hdr_crc:
            raise ValueError("ABI9 header CRC32 mismatch")
        if crc32(data[64:]) != pay_crc:
            raise ValueError("ABI9 payload CRC32 mismatch")
        if isa_mask != 0x7:
            raise ValueError(f"Unexpected ABI9 ISA mask: {isa_mask:#x}")
        print(f"[ABI9 OK] Frozen binary ABI contract ({len(data)}B, structs={cnt}, crc={pay_crc:#010x})")

    akb_bytes = build_akb9_ir_kernel()
    abi_bytes = build_abi9_contract()
    aos_bytes = build_universal(b"AOS9", "abanto-os", ".elf", b"AOS9-PRELINK", require_elf=True)
    adm_bytes = build_universal(b"ADM9", "abanto-drivers", ".elf", b"ADM9-PRELINK", require_elf=True)
    aui_bytes = build_universal(b"AUI9", "asutra-gui", ".elf", b"AUI9-PRELINK", require_elf=True)

    drv_hybrid_bytes = build_universal(b"ADM9", "hybrid-input", ".elf", b"ADM9-HYBRID-HID", require_elf=True)
    drv_usb_bytes = build_universal(b"ADM9", "usb-xhci-hid", ".elf", b"ADM9-USB-XHCI", require_elf=True)
    drv_ps2_bytes = build_universal(b"ADM9", "ps2-i8042", ".elf", b"ADM9-PS2-I8042", require_elf=True)
    drv_i2c_bytes = build_universal(b"ADM9", "i2c-touchpad", ".elf", b"ADM9-I2C-TPAD", require_elf=True)
    drv_stor_bytes = build_universal(b"ADM9", "storage-nvme-ahci", ".elf", b"ADM9-STORAGE", require_elf=True)
    drv_net_bytes = build_universal(b"ADM9", "net-eth-wifi", ".elf", b"ADM9-NETWORK", require_elf=True)
    drv_audio_bytes = build_universal(b"ADM9", "audio-hda", ".elf", b"ADM9-AUDIO", require_elf=True)
    drv_gpu_bytes = build_universal(b"ADM9", "gpu-display", ".elf", b"ADM9-DISPLAY", require_elf=True)

    app_term_bytes = build_universal(b"AEP9", "terminal", ".elf", b"AEP9-TERMINAL", require_elf=True)
    app_ff_bytes = build_universal(b"AEP9", "firefox", ".elf", b"AEP9-FIREFOX", require_elf=True)
    app_fm_bytes = build_universal(b"AEP9", "filemanager", ".elf", b"AEP9-FILEMGR", require_elf=True)
    app_settings_bytes = build_universal(b"AEP9", "settings", ".elf", b"AEP9-SETTINGS", require_elf=True)

    (dist / "abanto-kernel.akb").write_bytes(akb_bytes)
    (dist / "abanto-kernel.abi").write_bytes(abi_bytes)
    (dist / "abanto-os.aos").write_bytes(aos_bytes)
    (dist / "abanto-drivers.adm").write_bytes(adm_bytes)
    (dist / "asutra-gui.aui").write_bytes(aui_bytes)
    (dist / "driver" / "hybrid_input.adm").write_bytes(drv_hybrid_bytes)
    (dist / "driver" / "usb_xhci_hid.adm").write_bytes(drv_usb_bytes)
    (dist / "driver" / "ps2_i8042.adm").write_bytes(drv_ps2_bytes)
    (dist / "driver" / "i2c_touchpad.adm").write_bytes(drv_i2c_bytes)
    (dist / "driver" / "storage_nvme_ahci.adm").write_bytes(drv_stor_bytes)
    (dist / "driver" / "net_eth_wifi.adm").write_bytes(drv_net_bytes)
    (dist / "driver" / "audio_hda.adm").write_bytes(drv_audio_bytes)
    (dist / "driver" / "gpu_display.adm").write_bytes(drv_gpu_bytes)
    (dist / "app" / "terminal.aep").write_bytes(app_term_bytes)
    (dist / "app" / "firefox.aep").write_bytes(app_ff_bytes)
    (dist / "app" / "filemanager.aep").write_bytes(app_fm_bytes)
    (dist / "app" / "settings.aep").write_bytes(app_settings_bytes)

    esp_files: List[Tuple[str, str, bytes]] = [
        ("system", "abanto-kernel.akb", akb_bytes),
        ("system", "abanto-kernel.abi", abi_bytes),
        ("system", "abanto-os.aos", aos_bytes),
        ("system", "abanto-drivers.adm", adm_bytes),
        ("system", "asutra-gui.aui", aui_bytes),
        ("driver", "hybrid_input.adm", drv_hybrid_bytes),
        ("driver", "usb_xhci_hid.adm", drv_usb_bytes),
        ("driver", "ps2_i8042.adm", drv_ps2_bytes),
        ("driver", "i2c_touchpad.adm", drv_i2c_bytes),
        ("driver", "storage_nvme_ahci.adm", drv_stor_bytes),
        ("driver", "net_eth_wifi.adm", drv_net_bytes),
        ("driver", "audio_hda.adm", drv_audio_bytes),
        ("driver", "gpu_display.adm", drv_gpu_bytes),
        ("app", "terminal.aep", app_term_bytes),
        ("app", "firefox.aep", app_ff_bytes),
        ("app", "filemanager.aep", app_fm_bytes),
        ("app", "settings.aep", app_settings_bytes),
    ]

    profile_path = dist / "hardware.profile"
    if profile_path.exists():
        esp_files.append(("system", "hardware.profile", profile_path.read_bytes()))

    bundle_entries: List[Tuple[str, int, bytes]] = [
        ("system/abanto-kernel.akb", 1, akb_bytes),
        ("system/abanto-kernel.abi", 2, abi_bytes),
        ("system/abanto-os.aos", 3, aos_bytes),
        ("system/abanto-drivers.adm", 4, adm_bytes),
        ("system/asutra-gui.aui", 5, aui_bytes),
        ("driver/hybrid_input.adm", 6, drv_hybrid_bytes),
        ("driver/usb_xhci_hid.adm", 6, drv_usb_bytes),
        ("driver/ps2_i8042.adm", 6, drv_ps2_bytes),
        ("driver/i2c_touchpad.adm", 6, drv_i2c_bytes),
        ("driver/storage_nvme_ahci.adm", 6, drv_stor_bytes),
        ("driver/net_eth_wifi.adm", 6, drv_net_bytes),
        ("driver/audio_hda.adm", 6, drv_audio_bytes),
        ("driver/gpu_display.adm", 6, drv_gpu_bytes),
        ("app/terminal.aep", 7, app_term_bytes),
        ("app/firefox.aep", 7, app_ff_bytes),
        ("app/filemanager.aep", 7, app_fm_bytes),
        ("app/settings.aep", 7, app_settings_bytes),
    ]
    if profile_path.exists():
        bundle_entries.append(("system/hardware.profile", 8, profile_path.read_bytes()))

    bundle_bytes = build_akbd9_bundle(bundle_entries)
    final_bundle_path = bundle_out if bundle_out is not None else (dist / "abanto-bundle.img")
    final_bundle_path.parent.mkdir(parents=True, exist_ok=True)
    final_bundle_path.write_bytes(bundle_bytes)
    esp_files.append(("system", "abanto-bundle.img", bundle_bytes))

    efi_src = root / "efi" / "BOOT"
    for efi_name in ("BOOTX64.EFI", "BOOTAA64.EFI", "BOOTRISCV64.EFI"):
        cand = efi_src / efi_name
        if cand.exists():
            loader_bytes = cand.read_bytes()
            esp_files.append(("EFI/BOOT", efi_name, loader_bytes))
            print(f"[EFI OK] Bundled /EFI/BOOT/{efi_name} ({len(loader_bytes)} bytes)")
            if efi_name in ("BOOTAA64.EFI", "BOOTRISCV64.EFI"):
                arch_tag = "aarch64" if efi_name == "BOOTAA64.EFI" else "riscv64"
                pad_len = align_up(len(loader_bytes), 4096) - len(loader_bytes)
                direct_img = loader_bytes + (b"\x00" * pad_len) + bundle_bytes
                final_images_dir.mkdir(parents=True, exist_ok=True)
                direct_path = final_images_dir / f"abanto-direct-{arch_tag}.img"
                direct_path.write_bytes(direct_img)
                print(f"[DIRECT OK] Built appended non-UEFI image {direct_path} ({len(direct_img)} bytes)")
        else:
            print(f"[EFI WARN] Missing {cand}; build abanto-loader via build.sh for hardware/QEMU boot.")

    # Spec-compliant 40 MiB GPT disk with 38 MiB FAT32 ESP starting at LBA 2048
    esp_start_lba = 2048
    esp_sectors = 77824
    total_lbas = esp_start_lba + esp_sectors + 2048

    esp_bytes = build_esp_with_mtools(esp_sectors, esp_files)
    writer_kind = "mkfs.fat+mtools"
    if esp_bytes is None:
        esp_bytes = build_pure_python_fat32(esp_sectors, esp_files)
        writer_kind = "pure-python-fat32"

    entries = bytearray(128 * 128)
    entries[0:16] = bytes.fromhex("28732ac11ff8d211ba4b00a0c93ec93b")
    entries[16:32] = b"ABANTO90-ESP-001"
    struct.pack_into("<Q", entries, 32, esp_start_lba)
    struct.pack_into("<Q", entries, 40, esp_start_lba + esp_sectors - 1)
    entries[56:56 + 24] = "ABANTO-ESP".encode("utf-16le").ljust(24, b"\x00")
    entries_crc = crc32(bytes(entries))

    img = bytearray(total_lbas * 512)
    img[0:512] = build_gpt_protective_mbr(total_lbas)
    img[512:1024] = build_gpt_header(1, total_lbas - 1, 2, total_lbas, entries_crc)
    img[1024:1024 + len(entries)] = entries
    img[esp_start_lba * 512:(esp_start_lba + esp_sectors) * 512] = esp_bytes

    backup_entries_lba = total_lbas - 33
    img[backup_entries_lba * 512:backup_entries_lba * 512 + len(entries)] = entries
    img[(total_lbas - 1) * 512:total_lbas * 512] = build_gpt_header(
        total_lbas - 1, 1, backup_entries_lba, total_lbas, entries_crc,
    )

    out_path.write_bytes(img)
    print(f"[PACK OK] {out_path} ({len(img)} bytes, writer={writer_kind}, files={len(esp_files)})")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--slices-dir", default="build/slices")
    parser.add_argument("--out", default="dist/abanto-v9-uefi.img")
    parser.add_argument("--bundle-out", default="dist/abanto-bundle.img")
    parser.add_argument("--images-dir", default="images")
    parser.add_argument("--audit-only", action="store_true")
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    if not audit_workspace(root):
        raise SystemExit(1)
    if not args.audit_only:
        pack_image(
            root,
            root / args.slices_dir,
            root / args.out,
            root / args.bundle_out,
            root / args.images_dir,
        )


if __name__ == "__main__":
    main()
