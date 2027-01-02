//! Pure `#![no_std]`, zero-heap **Multi-ISA Native Machine Code Synthesizer** for `AKB9-IR`.
//! Translates architecture-neutral `AKB9-IR` bytecode directly into executable native
//! machine code inside `EfiLoaderCode` pages tailored to the active CPU ISA and scanned
//! `AHWP9` hardware profile.

use abanto_abi::{
    Akb9IrHeader, Akb9IrInst, Akb9IrOp, BootHandoff, IsaKind, SavedHardwareProfile,
};
use core::ptr::read_unaligned;

#[cfg(target_arch = "x86_64")]
pub type SynthOpFn = extern "efiapi" fn(*mut SynthRuntimeCtx, u64) -> i32;
#[cfg(not(target_arch = "x86_64"))]
pub type SynthOpFn = extern "C" fn(*mut SynthRuntimeCtx, u64) -> i32;

#[cfg(target_arch = "x86_64")]
pub type SynthEntryFn = extern "efiapi" fn(*mut SynthRuntimeCtx) -> !;
#[cfg(not(target_arch = "x86_64"))]
pub type SynthEntryFn = extern "C" fn(*mut SynthRuntimeCtx) -> !;

/// Host runtime operations bound into freshly synthesized native machine code.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SynthOps {
    pub scan_check: SynthOpFn,
    pub init_mmu: SynthOpFn,
    pub init_intc_timer: SynthOpFn,
    pub init_smp_sched: SynthOpFn,
    pub mint_caps: SynthOpFn,
    pub bind_drivers: SynthOpFn,
    pub hotplug_daemon: SynthOpFn,
    pub emit_serial: SynthOpFn,
    pub handoff_os: SynthOpFn,
    pub handoff_gui: SynthOpFn,
    pub enter_idle_tick: SynthOpFn,
}

/// Live execution context passed in the first register to synthesized native code.
#[repr(C)]
pub struct SynthRuntimeCtx {
    pub handoff: BootHandoff,
    pub profile: SavedHardwareProfile,
    pub os_entry_addr: u64,
    pub drv_entry_addr: u64,
    pub gui_entry_addr: u64,
    pub gui_fb_cap_slot: u32,
    pub minted_caps: u32,
    pub bound_drivers: u32,
    pub mmu_mapped_pages: u32,
    pub irq_vectors_configured: u32,
    pub active_tasks: u32,
    pub afs24_generation: u32,
    pub hotplug_events: u32,
    pub os_handoff_ok: u8,
    pub mmu_ready: u8,
    pub intc_timer_ready: u8,
    pub hotplug_ready: u8,
    pub cache_status: u8,
    pub _pad0: [u8; 3],
    pub ir_inst_count: u32,
    pub ir_crc32: u32,
    pub synthesized_bytes: u32,
    pub steps_executed: u32,
    pub gui_rc: i32,
    pub gui_frame_seq: u32,
}

struct CodeBuf {
    ptr: *mut u8,
    cap: usize,
    len: usize,
}

impl CodeBuf {
    #[inline]
    fn new(ptr: *mut u8, cap: usize) -> Self {
        Self { ptr, cap, len: 0 }
    }

    #[inline]
    fn push_u8(&mut self, b: u8) -> bool {
        if self.len >= self.cap {
            return false;
        }
        // SAFETY: Caller supplies writable `EfiLoaderCode` buffer of size `cap`.
        unsafe { *self.ptr.add(self.len) = b };
        self.len += 1;
        true
    }

    #[inline]
    fn push_bytes(&mut self, bytes: &[u8]) -> bool {
        let mut i = 0usize;
        while i < bytes.len() {
            if !self.push_u8(bytes[i]) {
                return false;
            }
            i += 1;
        }
        true
    }

    #[inline]
    fn push_u32(&mut self, v: u32) -> bool {
        self.push_bytes(&v.to_le_bytes())
    }

    #[inline]
    fn push_u64(&mut self, v: u64) -> bool {
        self.push_bytes(&v.to_le_bytes())
    }
}

fn resolve_op_addr(opcode: u16, ops: &SynthOps) -> Option<u64> {
    let addr = match opcode {
        Akb9IrOp::SCAN_CHECK => ops.scan_check as usize as u64,
        Akb9IrOp::INIT_MMU => ops.init_mmu as usize as u64,
        Akb9IrOp::INIT_INTC_TIMER => ops.init_intc_timer as usize as u64,
        Akb9IrOp::INIT_SMP_SCHED => ops.init_smp_sched as usize as u64,
        Akb9IrOp::MINT_CAPS => ops.mint_caps as usize as u64,
        Akb9IrOp::BIND_DRIVERS => ops.bind_drivers as usize as u64,
        Akb9IrOp::HOTPLUG_DAEMON => ops.hotplug_daemon as usize as u64,
        Akb9IrOp::EMIT_SERIAL => ops.emit_serial as usize as u64,
        Akb9IrOp::HANDOFF_OS => ops.handoff_os as usize as u64,
        Akb9IrOp::HANDOFF_GUI => ops.handoff_gui as usize as u64,
        Akb9IrOp::ENTER_IDLE_LOOP => ops.enter_idle_tick as usize as u64,
        _ => return None,
    };
    Some(addr)
}

fn read_inst(stream: &[u8], idx: usize) -> Akb9IrInst {
    // SAFETY: Caller verified `stream.len() == count * 16`.
    unsafe { read_unaligned(stream.as_ptr().add(idx * 16).cast::<Akb9IrInst>()) }
}

/// Real x86_64 native machine code emitter (Microsoft x64 EFI ABI: `rcx`, `rdx`,
/// 16-byte stack alignment with 40-byte shadow/frame area, callee-saved `r12`).
pub fn emit_x86_64(
    out_ptr: *mut u8,
    out_cap: usize,
    header: &Akb9IrHeader,
    stream: &[u8],
    ops: &SynthOps,
) -> Option<usize> {
    let mut cb = CodeBuf::new(out_ptr, out_cap);

    // push rbp; mov rbp, rsp; push r12; sub rsp, 40; mov r12, rcx
    if !cb.push_bytes(&[0x55, 0x48, 0x89, 0xE5, 0x41, 0x54, 0x48, 0x83, 0xEC, 0x28, 0x49, 0x89, 0xCC]) {
        return None;
    }

    let count = header.ir_inst_count as usize;
    let mut i = 0usize;
    while i < count {
        let inst = read_inst(stream, i);
        match inst.opcode {
            Akb9IrOp::NOP => {
                if !cb.push_u8(0x90) {
                    return None;
                }
            }
            Akb9IrOp::ENTER_IDLE_LOOP => {
                let fn_addr = resolve_op_addr(Akb9IrOp::ENTER_IDLE_LOOP, ops)?;
                let loop_start = cb.len;
                // mov rcx, r12; mov rdx, imm64; mov rax, fn_addr; call rax; pause; jmp loop_start
                if !cb.push_bytes(&[0x4C, 0x89, 0xE1]) {
                    return None;
                }
                if !cb.push_bytes(&[0x48, 0xBA]) || !cb.push_u64(inst.imm64) {
                    return None;
                }
                if !cb.push_bytes(&[0x48, 0xB8]) || !cb.push_u64(fn_addr) {
                    return None;
                }
                if !cb.push_bytes(&[0xFF, 0xD0, 0xF3, 0x90]) {
                    return None;
                }
                let rel = (loop_start as i64 - (cb.len as i64 + 5)) as i32;
                if !cb.push_u8(0xE9) || !cb.push_bytes(&rel.to_le_bytes()) {
                    return None;
                }
            }
            Akb9IrOp::RET => {
                // add rsp, 40; pop r12; pop rbp; ret
                if !cb.push_bytes(&[0x48, 0x83, 0xC4, 0x28, 0x41, 0x5C, 0x5D, 0xC3]) {
                    return None;
                }
            }
            _ => {
                let fn_addr = resolve_op_addr(inst.opcode, ops)?;
                // mov rcx, r12
                if !cb.push_bytes(&[0x4C, 0x89, 0xE1]) {
                    return None;
                }
                // mov rdx, imm64
                if !cb.push_bytes(&[0x48, 0xBA]) || !cb.push_u64(inst.imm64) {
                    return None;
                }
                // mov rax, fn_addr
                if !cb.push_bytes(&[0x48, 0xB8]) || !cb.push_u64(fn_addr) {
                    return None;
                }
                // call rax
                if !cb.push_bytes(&[0xFF, 0xD0]) {
                    return None;
                }
            }
        }
        i += 1;
    }

    if !cb.push_bytes(&[0xF4, 0xEB, 0xFD]) {
        return None;
    }
    Some(cb.len)
}

#[inline]
fn aarch64_emit_mov64(cb: &mut CodeBuf, rd: u32, val: u64) -> bool {
    let hw0 = (val & 0xFFFF) as u32;
    let hw1 = ((val >> 16) & 0xFFFF) as u32;
    let hw2 = ((val >> 32) & 0xFFFF) as u32;
    let hw3 = ((val >> 48) & 0xFFFF) as u32;
    if !cb.push_u32(0xD280_0000 | (hw0 << 5) | (rd & 0x1F)) {
        return false;
    }
    if hw1 != 0 && !cb.push_u32(0xF2A0_0000 | (hw1 << 5) | (rd & 0x1F)) {
        return false;
    }
    if hw2 != 0 && !cb.push_u32(0xF2C0_0000 | (hw2 << 5) | (rd & 0x1F)) {
        return false;
    }
    if hw3 != 0 && !cb.push_u32(0xF2E0_0000 | (hw3 << 5) | (rd & 0x1F)) {
        return false;
    }
    true
}

/// Real AArch64 (ARMv8-A) native machine code emitter (AAPCS64: `x0`, `x1`, `x19`).
pub fn emit_aarch64(
    out_ptr: *mut u8,
    out_cap: usize,
    header: &Akb9IrHeader,
    stream: &[u8],
    ops: &SynthOps,
) -> Option<usize> {
    let mut cb = CodeBuf::new(out_ptr, out_cap);

    for insn in [0xA9BE_7BFDu32, 0x9100_03FD, 0xF900_0BF3, 0xAA00_03F3] {
        if !cb.push_u32(insn) {
            return None;
        }
    }

    let count = header.ir_inst_count as usize;
    let mut i = 0usize;
    while i < count {
        let inst = read_inst(stream, i);
        match inst.opcode {
            Akb9IrOp::NOP => {
                if !cb.push_u32(0xD503_201F) {
                    return None;
                }
            }
            Akb9IrOp::ENTER_IDLE_LOOP => {
                let fn_addr = resolve_op_addr(Akb9IrOp::ENTER_IDLE_LOOP, ops)?;
                let loop_start = cb.len;
                if !cb.push_u32(0xAA13_03E0) {
                    return None;
                }
                if !aarch64_emit_mov64(&mut cb, 1, inst.imm64) {
                    return None;
                }
                if !aarch64_emit_mov64(&mut cb, 16, fn_addr) {
                    return None;
                }
                // blr x16; yield; b loop_start
                if !cb.push_u32(0xD63F_0200) || !cb.push_u32(0xD503_203F) {
                    return None;
                }
                let delta_words = ((loop_start as isize) - (cb.len as isize)) / 4;
                if !cb.push_u32(0x1400_0000 | ((delta_words as u32) & 0x03FF_FFFF)) {
                    return None;
                }
            }
            Akb9IrOp::RET => {
                for insn in [0xF940_0BF3u32, 0xA8C2_7BFD, 0xD65F_03C0] {
                    if !cb.push_u32(insn) {
                        return None;
                    }
                }
            }
            _ => {
                let fn_addr = resolve_op_addr(inst.opcode, ops)?;
                if !cb.push_u32(0xAA13_03E0) {
                    return None;
                }
                if !aarch64_emit_mov64(&mut cb, 1, inst.imm64) {
                    return None;
                }
                if !aarch64_emit_mov64(&mut cb, 16, fn_addr) {
                    return None;
                }
                if !cb.push_u32(0xD63F_0200) {
                    return None;
                }
            }
        }
        i += 1;
    }

    if !cb.push_u32(0xD503_207F) || !cb.push_u32(0x17FF_FFFF) {
        return None;
    }
    Some(cb.len)
}

#[inline]
fn riscv64_emit_li64(cb: &mut CodeBuf, rd: u32, val: u64) -> bool {
    let r = rd & 0x1F;
    if !cb.push_u32(0x0000_0013 | (r << 7)) {
        return false;
    }
    let mut started = false;
    let mut shift = 56i32;
    while shift >= 0 {
        let byte = ((val >> (shift as u32)) & 0xFF) as u32;
        if started {
            if !cb.push_u32(0x0080_1013 | (r << 15) | (r << 7)) {
                return false;
            }
        }
        if byte != 0 {
            if !cb.push_u32(0x0000_6013 | (byte << 20) | (r << 15) | (r << 7)) {
                return false;
            }
            started = true;
        }
        shift -= 8;
    }
    true
}

/// Real RISC-V 64 (RV64I) native machine code emitter (LP64 ABI: `a0`, `a1`, `s1`, `t0`).
pub fn emit_riscv64(
    out_ptr: *mut u8,
    out_cap: usize,
    header: &Akb9IrHeader,
    stream: &[u8],
    ops: &SynthOps,
) -> Option<usize> {
    let mut cb = CodeBuf::new(out_ptr, out_cap);

    for insn in [
        0xFE01_0113u32,
        0x0011_3C23,
        0x0081_3823,
        0x0091_3423,
        0x0201_0413,
        0x0005_0493,
    ] {
        if !cb.push_u32(insn) {
            return None;
        }
    }

    let count = header.ir_inst_count as usize;
    let mut i = 0usize;
    while i < count {
        let inst = read_inst(stream, i);
        match inst.opcode {
            Akb9IrOp::NOP => {
                if !cb.push_u32(0x0000_0013) {
                    return None;
                }
            }
            Akb9IrOp::ENTER_IDLE_LOOP => {
                let fn_addr = resolve_op_addr(Akb9IrOp::ENTER_IDLE_LOOP, ops)?;
                let loop_start = cb.len;
                if !cb.push_u32(0x0004_8513) {
                    return None;
                }
                if !riscv64_emit_li64(&mut cb, 11, inst.imm64) {
                    return None;
                }
                if !riscv64_emit_li64(&mut cb, 5, fn_addr) {
                    return None;
                }
                if !cb.push_u32(0x0002_80E7) || !cb.push_u32(0x0000_0013) {
                    return None;
                }
                let imm = ((loop_start as isize) - (cb.len as isize)) as i32 as u32;
                let j_imm = ((imm & 0x0010_0000) << 11)
                    | ((imm & 0x0000_07FE) << 20)
                    | ((imm & 0x0000_0800) << 9)
                    | (imm & 0x000F_F000);
                if !cb.push_u32(0x0000_006F | j_imm) {
                    return None;
                }
            }
            Akb9IrOp::RET => {
                for insn in [0x0081_3483u32, 0x0101_3403, 0x0181_3083, 0x0201_0113, 0x0000_8067] {
                    if !cb.push_u32(insn) {
                        return None;
                    }
                }
            }
            _ => {
                let fn_addr = resolve_op_addr(inst.opcode, ops)?;
                if !cb.push_u32(0x0004_8513) {
                    return None;
                }
                if !riscv64_emit_li64(&mut cb, 11, inst.imm64) {
                    return None;
                }
                if !riscv64_emit_li64(&mut cb, 5, fn_addr) {
                    return None;
                }
                if !cb.push_u32(0x0002_80E7) {
                    return None;
                }
            }
        }
        i += 1;
    }

    if !cb.push_u32(0x1050_0073) || !cb.push_u32(0xFFDF_F06F) {
        return None;
    }
    Some(cb.len)
}

/// Universal architecture-neutral code-synthesis cache coherency barrier.
/// Ensures freshly emitted machine code (`AKNC9`) or relocated executable slices
/// are cleaned from data caches, invalidated in instruction caches, and ordered
/// across the CPU pipeline before control transfers to `base`.
#[inline]
pub fn sync_code_cache(base: *const u8, len: usize) {
    if base.is_null() || len == 0 {
        return;
    }

    #[cfg(target_arch = "x86_64")]
    // SAFETY: Serialize freshly emitted machine-code stores and instruction fetch pipeline;
    // `rbx` is preserved across `cpuid` for PIC (`-C relocation-model=pic`) compliance.
    unsafe {
        let _ = (base, len);
        core::arch::asm!(
            "mfence",
            "push rbx",
            "xor eax, eax",
            "cpuid",
            "pop rbx",
            "lfence",
            out("eax") _,
            out("ecx") _,
            out("edx") _,
            options(preserves_flags),
        );
    }

    #[cfg(target_arch = "aarch64")]
    // SAFETY: Clean D-cache lines to PoU using CTR_EL0.DminLine, then invalidate I-cache lines
    // to PoU using CTR_EL0.IminLine with inner-shareable data/instruction barriers.
    unsafe {
        let ctr: u64;
        core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack, preserves_flags));
        let dmin_shift = ((ctr >> 16) & 0xF) as u32;
        let imin_shift = (ctr & 0xF) as u32;
        let dline = (4usize << dmin_shift).max(16);
        let iline = (4usize << imin_shift).max(16);
        let end = (base as usize).saturating_add(len);

        let mut daddr = (base as usize) & !(dline - 1);
        while daddr < end {
            core::arch::asm!("dc cvau, {}", in(reg) daddr, options(nostack, preserves_flags));
            daddr = daddr.saturating_add(dline);
        }
        core::arch::asm!("dsb ish", options(nostack, preserves_flags));

        let mut iaddr = (base as usize) & !(iline - 1);
        while iaddr < end {
            core::arch::asm!("ic ivau, {}", in(reg) iaddr, options(nostack, preserves_flags));
            iaddr = iaddr.saturating_add(iline);
        }
        core::arch::asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }

    #[cfg(target_arch = "riscv64")]
    // SAFETY: Order data stores before synchronizing instruction fetch stream for emitted RV64I bytes.
    unsafe {
        let _ = (base, len);
        core::arch::asm!("fence rw, rw", "fence.i", options(nostack, preserves_flags));
    }
}

/// Dispatches the active host architecture emitter and synchronizes instruction caches.
pub fn synthesize_from_ir(
    isa: IsaKind,
    out_ptr: *mut u8,
    out_cap: usize,
    header: &Akb9IrHeader,
    stream: &[u8],
    ops: &SynthOps,
) -> Option<usize> {
    let written = match isa {
        IsaKind::X86_64 => emit_x86_64(out_ptr, out_cap, header, stream, ops)?,
        IsaKind::AArch64 => emit_aarch64(out_ptr, out_cap, header, stream, ops)?,
        IsaKind::RiscV64 => emit_riscv64(out_ptr, out_cap, header, stream, ops)?,
        IsaKind::Unknown => return None,
    };

    sync_code_cache(out_ptr as *const u8, written);
    Some(written)
}
