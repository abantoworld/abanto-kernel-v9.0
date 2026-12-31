//! Pure `#![no_std]` Generic ELF64 PIE Module Loader.
//! Loads independent Ring-3/userland ELF64 `ET_DYN` modules (such as `asutra-gui.aui`)
//! from Limine preloaded module memory without linking any UI/OS code into the kernel.

use core::cell::UnsafeCell;
use core::ptr::{copy_nonoverlapping, read_unaligned, write_bytes, write_unaligned};

const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ET_DYN: u16 = 3;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;

const DT_NULL: i64 = 0;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_RELAENT: i64 = 9;

#[cfg(target_arch = "x86_64")]
const R_RELATIVE: u32 = 8; // R_X86_64_RELATIVE
#[cfg(target_arch = "aarch64")]
const R_RELATIVE: u32 = 1027; // R_AARCH64_RELATIVE
#[cfg(target_arch = "riscv64")]
const R_RELATIVE: u32 = 3; // R_RISCV_RELATIVE
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
const R_RELATIVE: u32 = 0;

const MODULE_ARENA_SIZE: usize = 512 * 1024;

#[repr(C, align(4096))]
struct AlignedArena(UnsafeCell<[u8; MODULE_ARENA_SIZE]>);

// SAFETY: Used once sequentially during kernel boot module dispatch.
unsafe impl Sync for AlignedArena {}

static MODULE_ARENA: AlignedArena = AlignedArena(UnsafeCell::new([0u8; MODULE_ARENA_SIZE]));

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

/// Ensures mapped pages covering `[start_va, start_va + size)` are executable.
#[cfg(target_arch = "x86_64")]
fn make_arena_executable(start_va: u64, size: usize, hhdm_offset: u64) -> bool {
    const IA32_EFER: u32 = 0xC000_0080;
    const EFER_NXE: u64 = 1 << 11;
    const CR4_LA57: u64 = 1 << 12;
    const PTE_PRESENT: u64 = 1 << 0;
    const PTE_HUGE: u64 = 1 << 7;
    const PTE_NX: u64 = 1 << 63;
    const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

    let efer_lo: u32;
    let efer_hi: u32;
    let cr3: u64;
    let cr4: u64;
    // SAFETY: Reading privileged x86_64 paging control registers in Ring-0.
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") IA32_EFER,
            out("eax") efer_lo,
            out("edx") efer_hi,
            options(nomem, nostack, preserves_flags),
        );
        core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
    }
    let efer = ((efer_hi as u64) << 32) | (efer_lo as u64);
    if (efer & EFER_NXE) == 0 {
        return true;
    }

    let top_level: u32 = if (cr4 & CR4_LA57) != 0 { 4 } else { 3 };
    let first_page = start_va & !0xFFF;
    let last_page = start_va.saturating_add(size as u64).saturating_add(0xFFF) & !0xFFF;
    let mut va = first_page;

    while va < last_page {
        let mut table_phys = cr3 & ADDR_MASK;
        let mut level = top_level;
        loop {
            let shift = 12 + level * 9;
            let idx = ((va >> shift) & 0x1FF) as usize;
            let entry_virt = table_phys.wrapping_add(hhdm_offset) as *mut u64;
            // SAFETY: Limine maps all page-table physical pages writable via HHDM.
            let entry = unsafe { core::ptr::read_volatile(entry_virt.add(idx)) };
            if (entry & PTE_PRESENT) == 0 {
                return false;
            }
            if (entry & PTE_NX) != 0 {
                unsafe { core::ptr::write_volatile(entry_virt.add(idx), entry & !PTE_NX) };
            }
            if level == 0 || (level <= 2 && (entry & PTE_HUGE) != 0) {
                unsafe {
                    core::arch::asm!("invlpg [{}]", in(reg) va, options(nostack, preserves_flags));
                }
                break;
            }
            table_phys = entry & ADDR_MASK;
            level -= 1;
        }
        va = va.saturating_add(4096);
    }

    // Flush TLB cleanly across paging caches after updating NX bits.
    unsafe {
        core::arch::asm!(
            "mov rax, cr3",
            "mov cr3, rax",
            out("rax") _,
            options(nostack, preserves_flags),
        );
    }
    true
}

#[cfg(target_arch = "aarch64")]
fn make_arena_executable(_start_va: u64, _size: usize, _hhdm_offset: u64) -> bool {
    // SAFETY: Synchronize data/instruction caches before branching to loaded code.
    unsafe {
        core::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
    true
}

#[cfg(target_arch = "riscv64")]
fn make_arena_executable(_start_va: u64, _size: usize, _hhdm_offset: u64) -> bool {
    // SAFETY: Fence instruction stream after loading module bytes.
    unsafe {
        core::arch::asm!("fence.i", options(nostack, preserves_flags));
    }
    true
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
fn make_arena_executable(_start_va: u64, _size: usize, _hhdm_offset: u64) -> bool {
    false
}

/// Unwraps a matching architecture ELF64 slice when given a 3-ISA Fat container
/// (`AUI9`/`AOS9`/`ADM9`/`AKB9`), or passes through a raw ELF64 slice directly.
fn resolve_elf_slice(mod_addr: u64, mod_size: u64) -> Option<(u64, u64)> {
    use abanto_abi::{
        ieee_crc32, Akb9FatHeader, ADM9_MAGIC, AKB9_MAGIC, AOS9_MAGIC, AUI9_MAGIC,
        ISA_AARCH64, ISA_RISCV64, ISA_X86_64,
    };
    if mod_addr == 0 || (mod_size as usize) < 64 {
        return None;
    }
    let ptr = mod_addr as *const u8;
    // SAFETY: Caller supplies a valid preloaded module buffer.
    let magic = unsafe { read_unaligned(ptr.cast::<[u8; 4]>()) };
    if magic == ELF_MAGIC {
        return Some((mod_addr, mod_size));
    }
    if magic == AUI9_MAGIC || magic == AOS9_MAGIC || magic == ADM9_MAGIC || magic == AKB9_MAGIC {
        if (mod_size as usize) < core::mem::size_of::<Akb9FatHeader>() {
            return None;
        }
        let fat: Akb9FatHeader = unsafe { read_unaligned(ptr.cast::<Akb9FatHeader>()) };
        if !fat.verify(magic, mod_size) {
            return None;
        }
        #[cfg(target_arch = "x86_64")]
        let isa_id = ISA_X86_64;
        #[cfg(target_arch = "aarch64")]
        let isa_id = ISA_AARCH64;
        #[cfg(target_arch = "riscv64")]
        let isa_id = ISA_RISCV64;
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
        let isa_id = 0u32;

        let desc = fat.find_slice(isa_id)?;
        let end = desc.offset.checked_add(desc.size)?;
        if end > mod_size {
            return None;
        }
        let slice_bytes = unsafe {
            core::slice::from_raw_parts(ptr.add(desc.offset as usize), desc.size as usize)
        };
        if ieee_crc32(slice_bytes) != desc.crc32 {
            return None;
        }
        return Some((mod_addr.wrapping_add(desc.offset), desc.size));
    }
    None
}

/// Validates, maps, relocates, and returns the entry address of a standalone
/// position-independent ELF64 `ET_DYN` module (or universal 3-ISA Fat container).
pub fn load_elf64_module(mod_addr: u64, mod_size: u64, hhdm_offset: u64) -> Option<u64> {
    let (mod_addr, mod_size) = resolve_elf_slice(mod_addr, mod_size)?;
    if mod_addr == 0 || (mod_size as usize) < core::mem::size_of::<Elf64Ehdr>() {
        return None;
    }
    let src = mod_addr as *const u8;
    let file_len = mod_size as usize;

    // SAFETY: `src..src + file_len` is validated non-null and sized by Limine.
    let ehdr: Elf64Ehdr = unsafe { read_unaligned(src.cast::<Elf64Ehdr>()) };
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
    if ph_end > file_len {
        return None;
    }

    // Pass 1: measure required virtual span and locate PT_DYNAMIC.
    let mut max_vaddr: usize = 0;
    let mut dyn_offset: usize = 0;
    let mut dyn_filesz: usize = 0;
    let mut i = 0usize;
    while i < ehdr.e_phnum as usize {
        let ph_ptr = unsafe { src.add(ehdr.e_phoff as usize + i * ehdr.e_phentsize as usize) };
        let ph: Elf64Phdr = unsafe { read_unaligned(ph_ptr.cast::<Elf64Phdr>()) };
        if ph.p_type == PT_LOAD {
            let seg_end = (ph.p_vaddr as usize).checked_add(ph.p_memsz as usize)?;
            let file_end = (ph.p_offset as usize).checked_add(ph.p_filesz as usize)?;
            if file_end > file_len || ph.p_filesz > ph.p_memsz {
                return None;
            }
            if seg_end > max_vaddr {
                max_vaddr = seg_end;
            }
        } else if ph.p_type == PT_DYNAMIC {
            let file_end = (ph.p_offset as usize).checked_add(ph.p_filesz as usize)?;
            if file_end > file_len {
                return None;
            }
            dyn_offset = ph.p_offset as usize;
            dyn_filesz = ph.p_filesz as usize;
        }
        i += 1;
    }

    if max_vaddr == 0 || max_vaddr > MODULE_ARENA_SIZE || (ehdr.e_entry as usize) >= max_vaddr {
        return None;
    }

    // SAFETY: Exclusively owned single-core boot loader arena.
    let arena = unsafe { (*MODULE_ARENA.0.get()).as_mut_ptr() };
    let load_base = arena as u64;
    unsafe { write_bytes(arena, 0, max_vaddr) };

    // Pass 2: copy PT_LOAD segments into the 4KB-aligned arena.
    i = 0;
    while i < ehdr.e_phnum as usize {
        let ph_ptr = unsafe { src.add(ehdr.e_phoff as usize + i * ehdr.e_phentsize as usize) };
        let ph: Elf64Phdr = unsafe { read_unaligned(ph_ptr.cast::<Elf64Phdr>()) };
        if ph.p_type == PT_LOAD && ph.p_filesz > 0 {
            unsafe {
                copy_nonoverlapping(
                    src.add(ph.p_offset as usize),
                    arena.add(ph.p_vaddr as usize),
                    ph.p_filesz as usize,
                );
            }
        }
        i += 1;
    }

    // Pass 3: apply RELATIVE relocations from PT_DYNAMIC (.rela.dyn).
    if dyn_filesz >= core::mem::size_of::<Elf64Dyn>() {
        let mut dt_rela: u64 = 0;
        let mut dt_relasz: u64 = 0;
        let mut dt_relaent: u64 = core::mem::size_of::<Elf64Rela>() as u64;
        let dyn_count = dyn_filesz / core::mem::size_of::<Elf64Dyn>();
        let mut d = 0usize;
        while d < dyn_count {
            let dyn_ptr = unsafe { src.add(dyn_offset + d * core::mem::size_of::<Elf64Dyn>()) };
            let entry: Elf64Dyn = unsafe { read_unaligned(dyn_ptr.cast::<Elf64Dyn>()) };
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
                let rela: Elf64Rela = unsafe { read_unaligned(arena.add(off).cast::<Elf64Rela>()) };
                let r_type = (rela.r_info & 0xFFFF_FFFF) as u32;
                if r_type == 0 {
                    // R_*_NONE
                } else if r_type == R_RELATIVE {
                    let target_off = rela.r_offset as usize;
                    if target_off.checked_add(8)? > max_vaddr {
                        return None;
                    }
                    let relocated = (load_base as i64).wrapping_add(rela.r_addend) as u64;
                    unsafe { write_unaligned(arena.add(target_off).cast::<u64>(), relocated) };
                } else {
                    return None;
                }
                off = off.checked_add(dt_relaent as usize)?;
            }
        }
    }

    if !make_arena_executable(load_base, max_vaddr, hhdm_offset) {
        return None;
    }

    Some(load_base.wrapping_add(ehdr.e_entry))
}
