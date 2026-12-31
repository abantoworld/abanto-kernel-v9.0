#!/usr/bin/env python3
"""Converts a RISC-V 64 PIE ELF64 loader into a valid PE32+ (0x5064) EFI image."""
import struct
import sys
from pathlib import Path


def align_up(v: int, a: int) -> int:
    return (v + a - 1) & ~(a - 1)


def elf2efi(src_elf: Path, out_efi: Path) -> None:
    elf = src_elf.read_bytes()
    assert elf[:4] == b"\x7fELF" and elf[4] == 2 and elf[5] == 1, "Not ELF64 LE"
    e_type, e_machine = struct.unpack_from("<HH", elf, 16)
    assert e_type == 3 and e_machine == 243, f"Expected ET_DYN EM_RISCV, got type={e_type} mach={e_machine}"
    e_entry, e_phoff = struct.unpack_from("<QQ", elf, 24)
    e_phentsize, e_phnum = struct.unpack_from("<HH", elf, 54)

    loads = []
    dyn_off = dyn_sz = 0
    for i in range(e_phnum):
        p_type, p_flags, p_off, p_va, _pa, p_fsz, p_msz, _al = struct.unpack_from(
            "<IIQQQQQQ", elf, e_phoff + i * e_phentsize
        )
        if p_type == 1 and p_msz > 0:
            loads.append((p_flags, p_off, p_va, p_fsz, p_msz))
        elif p_type == 2:
            dyn_off, dyn_sz = p_off, p_fsz

    assert loads and loads[0][2] >= 0x1000, f"Invalid PT_LOAD base {loads}"
    max_va = max(va + align_up(msz, 0x1000) for (_f, _o, va, _fsz, msz) in loads)
    mem = bytearray(max_va)
    for (_f, off, va, fsz, _msz) in loads:
        if fsz > 0:
            mem[va:va + fsz] = elf[off:off + fsz]

    dt_rela = dt_relasz = 0
    dt_relaent = 24
    for d in range(dyn_sz // 16):
        tag, val = struct.unpack_from("<qQ", elf, dyn_off + d * 16)
        if tag == 0:
            break
        elif tag == 7:
            dt_rela = val
        elif tag == 8:
            dt_relasz = val
        elif tag == 9:
            dt_relaent = val

    reloc_rvas = []
    if dt_rela and dt_relasz:
        for rva in range(dt_rela, dt_rela + dt_relasz, dt_relaent):
            r_off, r_info, r_addend = struct.unpack_from("<QQq", mem, rva)
            rtype = r_info & 0xFFFFFFFF
            if rtype == 3:
                struct.pack_into("<Q", mem, r_off, r_addend & 0xFFFFFFFFFFFFFFFF)
                reloc_rvas.append(r_off)
            elif rtype != 0:
                raise ValueError(f"Unsupported RISC-V relocation type {rtype}")

    reloc_blob = bytearray()
    if reloc_rvas:
        by_page = {}
        for rva in sorted(set(reloc_rvas)):
            by_page.setdefault(rva & ~0xFFF, []).append(rva & 0xFFF)
        for page_rva, offs in sorted(by_page.items()):
            entries = [(10 << 12) | o for o in offs]
            if len(entries) % 2 == 1:
                entries.append(0)
            blk_sz = 8 + 2 * len(entries)
            reloc_blob += struct.pack("<II", page_rva, blk_sz)
            for ent in entries:
                reloc_blob += struct.pack("<H", ent)
    else:
        reloc_blob += struct.pack("<II", 0x1000, 8)

    reloc_va = max_va
    sections = []
    file_cursor = 0x1000
    code_sz = data_sz = 0
    base_of_code = loads[0][2]

    for (_idx, (p_flags, _off, va, _fsz, msz)) in enumerate(loads):
        vsz = align_up(msz, 0x1000)
        rsz = align_up(msz, 0x200)
        raw = bytes(mem[va:va + rsz])
        if p_flags & 1:
            sname = b".text\x00\x00\x00"
            chars = 0x60000020
            code_sz += rsz
        elif p_flags & 2:
            sname = b".data\x00\x00\x00"
            chars = 0xC0000040
            data_sz += rsz
        else:
            sname = b".rodata\x00"
            chars = 0x40000040
            data_sz += rsz
        sections.append((sname, vsz, va, rsz, file_cursor, chars, raw))
        file_cursor += rsz

    reloc_vsz = align_up(len(reloc_blob), 0x1000)
    reloc_rsz = align_up(len(reloc_blob), 0x200)
    sections.append(
        (b".reloc\x00\x00", reloc_vsz, reloc_va, reloc_rsz, file_cursor, 0x42000040, bytes(reloc_blob).ljust(reloc_rsz, b"\x00"))
    )
    size_of_image = reloc_va + reloc_vsz

    hdrs = bytearray(0x1000)
    hdrs[0:2] = b"MZ"
    struct.pack_into("<I", hdrs, 0x3C, 0x80)
    hdrs[0x80:0x84] = b"PE\x00\x00"
    struct.pack_into("<HHIIIHH", hdrs, 0x84, 0x5064, len(sections), 0, 0, 0, 240, 0x022E)

    opt_off = 0x98
    struct.pack_into(
        "<HBBIIIIIQIIHHHHHHIIIIHHQQQQII",
        hdrs,
        opt_off,
        0x020B, 14, 0, code_sz, data_sz, 0, e_entry, base_of_code, 0,
        0x1000, 0x200, 0, 0, 0, 0, 0, 0, 0,
        size_of_image, 0x1000, 0, 10, 0x0040,
        0x100000, 0x10000, 0x100000, 0x1000, 0, 16,
    )
    struct.pack_into("<II", hdrs, opt_off + 112 + 5 * 8, reloc_va, len(reloc_blob))

    sec_off = opt_off + 240
    for sname, vsz, sva, rsz, raw_off, chars, _raw in sections:
        struct.pack_into("<8sIIIIIIHHI", hdrs, sec_off, sname, vsz, sva, rsz, raw_off, 0, 0, 0, 0, chars)
        sec_off += 40

    out = bytearray(hdrs)
    for _sname, _vsz, _sva, _rsz, _raw_off, _chars, raw in sections:
        out += raw
    out_efi.parent.mkdir(parents=True, exist_ok=True)
    out_efi.write_bytes(bytes(out))
    print(f"[ELF2EFI OK] {out_efi} (PE32+ Machine=0x5064, entry={hex(e_entry)}, relocs={len(reloc_rvas)}, size={len(out)}B)")


if __name__ == "__main__":
    elf2efi(Path(sys.argv[1]), Path(sys.argv[2]))
