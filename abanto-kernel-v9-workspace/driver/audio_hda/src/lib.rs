#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! Universal Multimedia / HD Audio & AC'97 Driver (`audio_hda.adm`).
//! Dynamically discovers & binds PCI Class `0x04` devices (`0x03` Intel HDA, `0x01` AC'97/Audio)
//! via `SavedHardwareProfile` and registers `AudioDeviceOps`.

use abanto_abi::driver_base::MmioRegion;
use abanto_abi::{
    ak_driver_base, node_matches_class, AbiStatus, Adm8Header, AudioDeviceOps, CapPerm,
    CapabilityToken, DeviceClass, DeviceLifecycleState, DriverAbiOp, DriverAbiRequest, DriverHandle,
    KernelServiceVTable, KlogLevel, LiveDeviceRegistry, PciClass, PowerState, SavedHardwareProfile,
    SubsystemKind, ABANTO_ABI_VERSION, ADM8_MAGIC, INVALID_DRIVER_ID, MAX_DRIVER_SLOTS,
    MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

ak_driver_base!();

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_AUDIO_HDA_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: PciClass::MULTIMEDIA,
    subclass_match: PciClass::AUDIO_HDA_SUB,
    prog_if_match: PciClass::WILDCARD,
    flags: 0x01,
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"audio_hda.adm\0\0\0\0\0\0\0",
};

const HDA_DMA_SIZE: usize = 8192; // Page 0: CORB (0x000), RIRB (0x400), BDL (0x800); Page 1: PCM staging
const OFF_CORB: usize = 0x0000;
const OFF_RIRB: usize = 0x0400;
const OFF_BDL: usize = 0x0800;
const OFF_PCM: usize = 0x1000;

// Intel HDA register offsets
const HDA_GCAP: u64 = 0x00;
const HDA_GCTL: u64 = 0x08;
const HDA_STATESTS: u64 = 0x0E;
const HDA_CORBLBASE: u64 = 0x40;
const HDA_CORBUBASE: u64 = 0x44;
const HDA_CORBWP: u64 = 0x48;
const HDA_CORBRP: u64 = 0x4A;
const HDA_CORBCTL: u64 = 0x4C;
const HDA_CORBSIZE: u64 = 0x4E;
const HDA_RIRBLBASE: u64 = 0x50;
const HDA_RIRBUBASE: u64 = 0x54;
const HDA_RIRBWP: u64 = 0x58;
const HDA_RINTCNT: u64 = 0x5A;
const HDA_RIRBCTL: u64 = 0x5C;
const HDA_RIRBSIZE: u64 = 0x5E;

// Output stream descriptor base offset (after ISS input streams)
const HDA_SD_CTL: u64 = 0x00;
const HDA_SD_CBL: u64 = 0x08;
const HDA_SD_LVI: u64 = 0x0C;
const HDA_SD_FMT: u64 = 0x12;
const HDA_SD_BDPL: u64 = 0x18;
const HDA_SD_BDPU: u64 = 0x1C;

#[repr(C)]
#[derive(Clone, Copy)]
struct HdaBdlEntry {
    addr: u64,
    length: u32,
    ioc: u32,
}

#[derive(Clone, Copy)]
struct AudioCtrlState {
    token: CapabilityToken,
    mmio: MmioRegion,
    corb_rirb_virt: *mut u8,
    corb_rirb_phys: u64,
    sample_rate: u32,
    channels: u8,
    bits_per_sample: u8,
    running: u8,
    hda_ready: u8,
    virtio_snd: u8,
    codec_addr: u8,
    dac_nid: u8,
    pin_nid: u8,
    corb_wp: u16,
    rirb_rp: u16,
    out_sd_base: u64,
    periods_submitted: u64,
    quarantined: u8,
}

impl AudioCtrlState {
    const fn empty() -> Self {
        Self {
            token: CapabilityToken::empty(),
            mmio: MmioRegion::empty(),
            corb_rirb_virt: core::ptr::null_mut(),
            corb_rirb_phys: 0,
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            running: 0,
            hda_ready: 0,
            virtio_snd: 0,
            codec_addr: 0,
            dac_nid: 0,
            pin_nid: 0,
            corb_wp: 0,
            rirb_rp: 0,
            out_sd_base: 0x80,
            periods_submitted: 0,
            quarantined: 0,
        }
    }
}

struct PollDeadline {
    start_ticks: u64,
    budget_ticks: u64,
    spins: u32,
    max_spins: u32,
}

impl PollDeadline {
    #[inline]
    fn start_ms(ms: u64, max_spins: u32) -> Self {
        let now = hw_timer_now();
        #[cfg(target_arch = "aarch64")]
        let budget = {
            let freq: u64;
            unsafe {
                core::arch::asm!("mrs {}, cntfrq_el0", out(reg) freq, options(nomem, nostack, preserves_flags));
            }
            if freq != 0 { (freq / 1000).max(1).saturating_mul(ms) } else { 0 }
        };
        #[cfg(target_arch = "x86_64")]
        let budget = ms.saturating_mul(3_000_000);
        #[cfg(target_arch = "riscv64")]
        let budget = ms.saturating_mul(50_000);
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
        let budget = 0;
        Self { start_ticks: now, budget_ticks: budget, spins: 0, max_spins }
    }

    #[inline]
    fn step(&mut self) -> bool {
        self.spins = self.spins.saturating_add(1);
        if self.spins >= self.max_spins {
            return false;
        }
        if self.budget_ticks != 0 && (self.spins & 0x3F) == 0 {
            let now = hw_timer_now();
            if now != self.start_ticks && now.wrapping_sub(self.start_ticks) >= self.budget_ticks {
                return false;
            }
        }
        core::hint::spin_loop();
        true
    }
}

#[inline]
fn hw_timer_now() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let lo: u32;
        let hi: u32;
        unsafe {
            core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
        }
        ((hi as u64) << 32) | (lo as u64)
    }
    #[cfg(target_arch = "aarch64")]
    {
        let v: u64;
        unsafe {
            core::arch::asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags));
        }
        v
    }
    #[cfg(target_arch = "riscv64")]
    {
        let v: u64;
        unsafe {
            core::arch::asm!("csrr {}, time", out(reg) v, options(nomem, nostack, preserves_flags));
        }
        v
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "riscv64")))]
    {
        0
    }
}

fn hda_encode_fmt(sample_rate: u32, channels: u8, bits: u8) -> u16 {
    let base_44 = sample_rate == 44_100 || sample_rate == 88_200 || sample_rate == 22_050;
    let bits_code: u16 = match bits {
        24 => 0x03,
        32 => 0x04,
        _ => 0x01, // 16-bit
    };
    let ch_code = (channels.saturating_sub(1) & 0x0F) as u16;
    ((base_44 as u16) << 14) | (bits_code << 4) | ch_code
}

fn hda_send_verb(st: &mut AudioCtrlState, codec: u8, nid: u8, verb: u32, payload: u32) -> Option<u32> {
    if st.quarantined != 0 || st.corb_rirb_virt.is_null() || !st.mmio.is_valid() {
        return None;
    }
    let cmd: u32 = ((codec as u32 & 0x0F) << 28)
        | ((nid as u32 & 0x7F) << 20)
        | if verb <= 0x0F {
            ((verb & 0x0F) << 16) | (payload & 0xFFFF)
        } else {
            ((verb & 0xFFF) << 8) | (payload & 0xFF)
        };
    let wp = (st.corb_wp + 1) & 0xFF;
    let corb_ptr = unsafe { st.corb_rirb_virt.add(OFF_CORB + (wp as usize) * 4).cast::<u32>() };
    unsafe { core::ptr::write_volatile(corb_ptr, cmd) };
    core::sync::atomic::fence(Ordering::SeqCst);
    let _ = st.mmio.write_u16(HDA_CORBWP, wp);
    st.corb_wp = wp;

    let mut dl = PollDeadline::start_ms(50, 50_000);
    loop {
        let rirb_wp = st.mmio.read_u16(HDA_RIRBWP).unwrap_or(st.rirb_rp);
        if rirb_wp != st.rirb_rp {
            let rp = (st.rirb_rp + 1) & 0xFF;
            let rirb_ent = unsafe { st.corb_rirb_virt.add(OFF_RIRB + (rp as usize) * 8).cast::<u64>() };
            let resp = unsafe { core::ptr::read_volatile(rirb_ent) };
            st.rirb_rp = rp;
            return Some(resp as u32);
        }
        if !dl.step() {
            st.quarantined = 1;
            return None;
        }
    }
}

fn init_hda_controller(st: &mut AudioCtrlState) -> bool {
    if !st.mmio.is_valid() || st.corb_rirb_virt.is_null() || st.corb_rirb_phys == 0 {
        return false;
    }
    let gcap = st.mmio.read_u16(HDA_GCAP).unwrap_or(0);
    if gcap == 0xFFFF {
        return false;
    }
    let iss = ((gcap >> 8) & 0x0F) as u64;
    st.out_sd_base = 0x80 + iss * 0x20;

    // De-assert GCTL.CRST (exit reset) and wait up to 50ms until controller reports CRST=1.
    let gctl = st.mmio.read_u32(HDA_GCTL).unwrap_or(0);
    let _ = st.mmio.write_u32(HDA_GCTL, gctl | 1);
    let mut dl = PollDeadline::start_ms(50, 50_000);
    let mut ready = false;
    loop {
        if (st.mmio.read_u32(HDA_GCTL).unwrap_or(0) & 1) != 0 {
            ready = true;
            break;
        }
        if !dl.step() {
            break;
        }
    }
    if !ready {
        st.quarantined = 1;
        return false;
    }

    // Small bounded settle delay for codec enumeration (`STATESTS`).
    let mut settle = PollDeadline::start_ms(2, 10_000);
    while settle.step() {}
    let statests = st.mmio.read_u16(HDA_STATESTS).unwrap_or(0);
    let mut codec = 0u8;
    while codec < 15 {
        if (statests & (1u16 << codec)) != 0 {
            break;
        }
        codec += 1;
    }
    if codec >= 15 {
        return false;
    }
    st.codec_addr = codec;

    // Stop CORB/RIRB engines, program DMA bases, set 256-entry ring size, and start.
    let _ = st.mmio.write_u8(HDA_CORBCTL, 0);
    let _ = st.mmio.write_u8(HDA_RIRBCTL, 0);
    unsafe { core::ptr::write_bytes(st.corb_rirb_virt, 0, HDA_DMA_SIZE) };

    let corb_phys = st.corb_rirb_phys + OFF_CORB as u64;
    let rirb_phys = st.corb_rirb_phys + OFF_RIRB as u64;
    let _ = st.mmio.write_u32(HDA_CORBLBASE, corb_phys as u32);
    let _ = st.mmio.write_u32(HDA_CORBUBASE, (corb_phys >> 32) as u32);
    let _ = st.mmio.write_u8(HDA_CORBSIZE, 0x02); // 256 entries
    let _ = st.mmio.write_u16(HDA_CORBRP, 0x8000);
    let _ = st.mmio.write_u16(HDA_CORBRP, 0x0000);
    let _ = st.mmio.write_u16(HDA_CORBWP, 0);

    let _ = st.mmio.write_u32(HDA_RIRBLBASE, rirb_phys as u32);
    let _ = st.mmio.write_u32(HDA_RIRBUBASE, (rirb_phys >> 32) as u32);
    let _ = st.mmio.write_u8(HDA_RIRBSIZE, 0x02); // 256 entries
    let _ = st.mmio.write_u16(HDA_RIRBWP, 0x8000);
    let _ = st.mmio.write_u16(HDA_RINTCNT, 1);

    let _ = st.mmio.write_u8(HDA_CORBCTL, 0x02); // CORBRUN
    let _ = st.mmio.write_u8(HDA_RIRBCTL, 0x02); // RIRBDMAEN
    st.corb_wp = 0;
    st.rirb_rp = 0;

    // Discover AFG subordinate node range and locate first Output DAC + Pin Complex.
    if let Some(sub) = hda_send_verb(st, codec, 0, 0xF00, 0x04) {
        let start_nid = ((sub >> 16) & 0xFF) as u8;
        let count = (sub & 0xFF) as u8;
        let mut g = start_nid;
        let mut afg_nid = 1u8;
        let mut gi = 0u8;
        while gi < count {
            if let Some(ft) = hda_send_verb(st, codec, g, 0xF00, 0x05) {
                if (ft & 0xFF) == 0x01 {
                    afg_nid = g;
                    break;
                }
            }
            g = g.wrapping_add(1);
            gi += 1;
        }
        // Power on AFG (D0).
        let _ = hda_send_verb(st, codec, afg_nid, 0x705, 0x00);
        if let Some(wsub) = hda_send_verb(st, codec, afg_nid, 0xF00, 0x04) {
            let ws = ((wsub >> 16) & 0xFF) as u8;
            let wc = (wsub & 0xFF) as u8;
            let mut wi = 0u8;
            while wi < wc {
                let nid = ws.wrapping_add(wi);
                if let Some(wcap) = hda_send_verb(st, codec, nid, 0xF00, 0x09) {
                    let wtype = (wcap >> 20) & 0x0F;
                    if wtype == 0x0 && st.dac_nid == 0 {
                        st.dac_nid = nid; // Audio Output Converter (DAC)
                    } else if wtype == 0x4 && st.pin_nid == 0 {
                        st.pin_nid = nid; // Pin Complex
                    }
                }
                wi += 1;
            }
        }
    }

    if st.dac_nid != 0 {
        let _ = hda_send_verb(st, codec, st.dac_nid, 0x705, 0x00); // D0
        let _ = hda_send_verb(st, codec, st.dac_nid, 0x706, 0x10); // Stream 1, Channel 0
        let _ = hda_send_verb(st, codec, st.dac_nid, 0x3, 0xB07F); // Unmute output amp
        let fmt = hda_encode_fmt(st.sample_rate, st.channels, st.bits_per_sample) as u32;
        let _ = hda_send_verb(st, codec, st.dac_nid, 0x2, fmt);
    }
    if st.pin_nid != 0 {
        let _ = hda_send_verb(st, codec, st.pin_nid, 0x705, 0x00); // D0
        let _ = hda_send_verb(st, codec, st.pin_nid, 0x707, 0x40); // Pin OUT enable
        let _ = hda_send_verb(st, codec, st.pin_nid, 0x70C, 0x02); // EAPD enable
        let _ = hda_send_verb(st, codec, st.pin_nid, 0x3, 0xB07F); // Unmute pin
    }

    st.hda_ready = 1;
    true
}

struct SyncAudioSlots(UnsafeCell<[AudioCtrlState; MAX_DRIVER_SLOTS]>);
// SAFETY: Managed sequentially per slot across C-ABI audio callbacks.
unsafe impl Sync for SyncAudioSlots {}

static AUDIO_SLOTS: SyncAudioSlots =
    SyncAudioSlots(UnsafeCell::new([const { AudioCtrlState::empty() }; MAX_DRIVER_SLOTS]));

static AUDIO_REGISTERED: AtomicBool = AtomicBool::new(false);
static SLOT_DRIVER_IDS: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_LAST_DETACHED: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_NEXT_GEN: [AtomicU16; MAX_DRIVER_SLOTS] =
    [const { AtomicU16::new(1) }; MAX_DRIVER_SLOTS];
static PRIMARY_SLOT: AtomicU32 = AtomicU32::new(0);

fn any_slot_active() -> bool {
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if SLOT_DRIVER_IDS[i].load(Ordering::Acquire) != INVALID_DRIVER_ID {
            return true;
        }
        i += 1;
    }
    false
}

fn adm_device_detach_impl(driver_id: u32) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };
    let idx = handle.slot_index() as usize;
    if idx >= MAX_DRIVER_SLOTS {
        return AbiStatus::NotFound as i32;
    }
    match SLOT_DRIVER_IDS[idx].compare_exchange(
        driver_id,
        INVALID_DRIVER_ID,
        Ordering::AcqRel,
        Ordering::Acquire,
    ) {
        Ok(_) => {
            SLOT_LAST_DETACHED[idx].store(driver_id, Ordering::Release);
            let next_gen = if handle.generation() == u16::MAX {
                1
            } else {
                handle.generation() + 1
            };
            if next_gen > SLOT_NEXT_GEN[idx].load(Ordering::Acquire)
                || handle.generation() == u16::MAX
            {
                SLOT_NEXT_GEN[idx].store(next_gen, Ordering::Release);
            }
            if !any_slot_active() {
                AUDIO_REGISTERED.store(false, Ordering::Release);
            }
            // SAFETY: Detach frees only this slot's CORB/RIRB DMA page and resets its state cleanly.
            let slots = unsafe { &mut *AUDIO_SLOTS.0.get() };
            let st = &mut slots[idx];
            if !st.corb_rirb_virt.is_null() {
                let _ = KSVC.free_dma(st.corb_rirb_virt, HDA_DMA_SIZE);
            }
            *st = AudioCtrlState::empty();
            AbiStatus::Ok as i32
        }
        Err(cur) => {
            if SLOT_LAST_DETACHED[idx].load(Ordering::Acquire) == driver_id
                || handle.generation() < SLOT_NEXT_GEN[idx].load(Ordering::Acquire)
            {
                AbiStatus::StaleHandle as i32
            } else if let Some(cur_h) = DriverHandle::from_raw(cur) {
                if cur_h.slot_index() == handle.slot_index() {
                    AbiStatus::StaleHandle as i32
                } else {
                    AbiStatus::NotFound as i32
                }
            } else {
                AbiStatus::NotFound as i32
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn adm_device_detach(driver_id: u32) -> i32 {
    adm_device_detach_impl(driver_id)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn adm_device_detach(driver_id: u32) -> i32 {
    adm_device_detach_impl(driver_id)
}

fn active_audio_slot<'a>(ctx: *mut c_void) -> Option<&'a mut AudioCtrlState> {
    if ctx.is_null() {
        return None;
    }
    // SAFETY: `ctx` points to `AUDIO_SLOTS` array.
    let slots = unsafe { &mut *ctx.cast::<[AudioCtrlState; MAX_DRIVER_SLOTS]>() };
    let primary = (PRIMARY_SLOT.load(Ordering::Acquire) as usize).min(MAX_DRIVER_SLOTS - 1);
    if slots[primary].token.active != 0 {
        return Some(&mut slots[primary]);
    }
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if slots[i].token.active != 0 {
            return Some(&mut slots[i]);
        }
        i += 1;
    }
    Some(&mut slots[primary])
}

#[inline]
fn refresh_audio_mmio(st: &mut AudioCtrlState) {
    if st.token.active != 0 && st.token.mmio_base != 0 {
        st.mmio = KSVC
            .map_mmio(&st.token)
            .unwrap_or_else(|| MmioRegion::from_token(&st.token, 0));
    }
}

fn audio_irq_handler_impl(_irq_vector: u32, ctx: *mut c_void) -> i32 {
    if !ctx.is_null() {
        // SAFETY: `ctx` points to this slot's `AudioCtrlState` (HDA INTSTS = 0x24).
        let st = unsafe { &mut *ctx.cast::<AudioCtrlState>() };
        refresh_audio_mmio(st);
        if st.mmio.is_valid() {
            let _ = st.mmio.read_u32(0x24);
        }
    }
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn audio_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    audio_on_power_state_change_impl(ctx, driver_id, action, target_state)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn audio_on_power_state_change(
    ctx: *mut c_void,
    driver_id: u32,
    action: u32,
    target_state: u32,
) -> i32 {
    audio_on_power_state_change_impl(ctx, driver_id, action, target_state)
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn audio_irq_handler(irq_vector: u32, ctx: *mut c_void) -> i32 {
    audio_irq_handler_impl(irq_vector, ctx)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn audio_irq_handler(irq_vector: u32, ctx: *mut c_void) -> i32 {
    audio_irq_handler_impl(irq_vector, ctx)
}

fn audio_configure_pcm_impl(
    ctx: *mut c_void,
    sample_rate: u32,
    channels: u8,
    bits_per_sample: u8,
) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if sample_rate == 0
        || channels == 0
        || (bits_per_sample != 16 && bits_per_sample != 24 && bits_per_sample != 32)
    {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_audio_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    refresh_audio_mmio(st);
    st.sample_rate = sample_rate;
    st.channels = channels;
    st.bits_per_sample = bits_per_sample;
    let fmt = hda_encode_fmt(sample_rate, channels, bits_per_sample);
    if st.hda_ready != 0 {
        let _ = st.mmio.write_u16(st.out_sd_base + HDA_SD_FMT, fmt);
        if st.dac_nid != 0 {
            let _ = hda_send_verb(st, st.codec_addr, st.dac_nid, 0x2, fmt as u32);
        }
    }
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn audio_configure_pcm(
    ctx: *mut c_void,
    sample_rate: u32,
    channels: u8,
    bits_per_sample: u8,
) -> i32 {
    audio_configure_pcm_impl(ctx, sample_rate, channels, bits_per_sample)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn audio_configure_pcm(
    ctx: *mut c_void,
    sample_rate: u32,
    channels: u8,
    bits_per_sample: u8,
) -> i32 {
    audio_configure_pcm_impl(ctx, sample_rate, channels, bits_per_sample)
}

fn audio_submit_dma_period_impl(ctx: *mut c_void, buf_phys: u64, frames: u32) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if buf_phys == 0 || frames == 0 {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_audio_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    if st.token.active == 0 || !st.token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    refresh_audio_mmio(st);
    let bytes = frames.saturating_mul((st.channels as u32) * ((st.bits_per_sample as u32) / 8)).max(16);
    if !st.corb_rirb_virt.is_null() {
        // Populate 2-entry HDA BDL pointing at caller's physical PCM buffer & staging fallback.
        let bdl_ptr = unsafe { st.corb_rirb_virt.add(OFF_BDL).cast::<HdaBdlEntry>() };
        unsafe {
            core::ptr::write_volatile(
                bdl_ptr,
                HdaBdlEntry {
                    addr: buf_phys,
                    length: bytes,
                    ioc: 1,
                },
            );
            core::ptr::write_volatile(
                bdl_ptr.add(1),
                HdaBdlEntry {
                    addr: st.corb_rirb_phys + OFF_PCM as u64,
                    length: 4096,
                    ioc: 0,
                },
            );
        }
        core::sync::atomic::fence(Ordering::SeqCst);
        if st.hda_ready != 0 {
            let bdl_phys = st.corb_rirb_phys + OFF_BDL as u64;
            let _ = st.mmio.write_u32(st.out_sd_base + HDA_SD_BDPL, bdl_phys as u32);
            let _ = st.mmio.write_u32(st.out_sd_base + HDA_SD_BDPU, (bdl_phys >> 32) as u32);
            let _ = st.mmio.write_u32(st.out_sd_base + HDA_SD_CBL, bytes);
            let _ = st.mmio.write_u16(st.out_sd_base + HDA_SD_LVI, 1);
            let fmt = hda_encode_fmt(st.sample_rate, st.channels, st.bits_per_sample);
            let _ = st.mmio.write_u16(st.out_sd_base + HDA_SD_FMT, fmt);
        } else if st.virtio_snd != 0 {
            let _ = st.mmio.write_u32(0x50, 2); // VirtIO-Sound TX virtqueue notify
        }
    }
    st.periods_submitted = st.periods_submitted.saturating_add(1);
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn audio_submit_dma_period(ctx: *mut c_void, buf_phys: u64, frames: u32) -> i32 {
    audio_submit_dma_period_impl(ctx, buf_phys, frames)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn audio_submit_dma_period(ctx: *mut c_void, buf_phys: u64, frames: u32) -> i32 {
    audio_submit_dma_period_impl(ctx, buf_phys, frames)
}

fn audio_capture_dma_period_impl(ctx: *mut c_void, buf_phys: u64, frames: u32) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    if buf_phys == 0 || frames == 0 {
        return AbiStatus::InvalidBuffer as i32;
    }
    let Some(st) = active_audio_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    if st.token.active == 0 || !st.token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn audio_capture_dma_period(ctx: *mut c_void, buf_phys: u64, frames: u32) -> i32 {
    audio_capture_dma_period_impl(ctx, buf_phys, frames)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn audio_capture_dma_period(ctx: *mut c_void, buf_phys: u64, frames: u32) -> i32 {
    audio_capture_dma_period_impl(ctx, buf_phys, frames)
}

fn audio_set_playback_state_impl(ctx: *mut c_void, running: u8) -> i32 {
    if ctx.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let Some(st) = active_audio_slot(ctx) else {
        return AbiStatus::NullPointer as i32;
    };
    refresh_audio_mmio(st);
    st.running = (running != 0) as u8;
    if st.hda_ready != 0 {
        let ctl = st.mmio.read_u32(st.out_sd_base + HDA_SD_CTL).unwrap_or(0);
        if running != 0 {
            // Stream 1 (bits 23:20 = 1), RUN (bit 1), IOCE (bit 2)
            let val = (ctl & 0xFF0F_FFFF) | (1 << 20) | (1 << 2) | (1 << 1);
            let _ = st.mmio.write_u32(st.out_sd_base + HDA_SD_CTL, val);
        } else {
            let _ = st.mmio.write_u32(st.out_sd_base + HDA_SD_CTL, ctl & !(1 << 1));
        }
    }
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn audio_set_playback_state(ctx: *mut c_void, running: u8) -> i32 {
    audio_set_playback_state_impl(ctx, running)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn audio_set_playback_state(ctx: *mut c_void, running: u8) -> i32 {
    audio_set_playback_state_impl(ctx, running)
}

fn audio_on_power_state_change_impl(
    ctx: *mut c_void,
    driver_id: u32,
    _action: u32,
    target_state: u32,
) -> i32 {
    let Some(state) = PowerState::from_u32(target_state) else {
        return AbiStatus::UnsupportedOp as i32;
    };
    let slots_ptr = if ctx.is_null() {
        AUDIO_SLOTS.0.get()
    } else {
        ctx.cast::<[AudioCtrlState; MAX_DRIVER_SLOTS]>()
    };
    let quiesce_audio = |st: &mut AudioCtrlState, pstate: PowerState| {
        if st.token.active == 0 {
            return;
        }
        if pstate != PowerState::Active {
            st.running = 0;
            if st.mmio.is_valid() {
                let _ = st.mmio.read_u32(0x08);
            }
        }
    };

    if driver_id != INVALID_DRIVER_ID && driver_id != 0 {
        let Some(handle) = DriverHandle::from_raw(driver_id) else {
            return AbiStatus::NotFound as i32;
        };
        let idx = handle.slot_index() as usize;
        if idx >= MAX_DRIVER_SLOTS {
            return AbiStatus::NotFound as i32;
        }
        if SLOT_DRIVER_IDS[idx].load(Ordering::Acquire) != driver_id {
            return AbiStatus::StaleHandle as i32;
        }
        // SAFETY: Validated slot index within driver-owned `AUDIO_SLOTS`.
        let st = unsafe { &mut (*slots_ptr)[idx] };
        quiesce_audio(st, state);
        core::sync::atomic::fence(Ordering::SeqCst);
        return AbiStatus::Ok as i32;
    }

    // SAFETY: Broadcast power state transition across all active audio slots.
    let slots = unsafe { &mut *slots_ptr };
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        quiesce_audio(&mut slots[i], state);
        i += 1;
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    AbiStatus::Ok as i32
}

struct SyncAudioOps(UnsafeCell<AudioDeviceOps>);
// SAFETY: Initialized prior to `register_subsystem` and read-only afterwards.
unsafe impl Sync for SyncAudioOps {}

static AUDIO_OPS: SyncAudioOps = SyncAudioOps(UnsafeCell::new(AudioDeviceOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<AudioDeviceOps>() as u32,
    sample_rate: 48_000,
    channels: 2,
    bits_per_sample: 16,
    flags: 0x01,
    configure_pcm: audio_configure_pcm,
    submit_dma_period: audio_submit_dma_period,
    capture_dma_period: audio_capture_dma_period,
    set_playback_state: audio_set_playback_state,
    ctx: AUDIO_SLOTS.0.get().cast::<c_void>(),
    _reserved: [0; 4],
}));

fn bind_audio_controller_slot(slot_idx: usize, token: &CapabilityToken) -> bool {
    if slot_idx >= MAX_DRIVER_SLOTS {
        return false;
    }
    if token.active == 0 || !token.has_perm(CapPerm::MMIO_READ | CapPerm::MMIO_WRITE) {
        return false;
    }
    let mmio = KSVC
        .map_mmio(token)
        .unwrap_or_else(|| MmioRegion::from_token(token, 0));

    // SAFETY: Sequential slot initialization path updating slot `slot_idx`.
    let slots = unsafe { &mut *AUDIO_SLOTS.0.get() };
    let st = &mut slots[slot_idx];
    if st.corb_rirb_virt.is_null() {
        let mut dma_phys = 0u64;
        let dma_virt = KSVC.alloc_dma(HDA_DMA_SIZE, 4096, &mut dma_phys);
        st.corb_rirb_virt = dma_virt;
        st.corb_rirb_phys = if dma_phys != 0 { dma_phys } else { dma_virt as u64 };
    }
    st.token = *token;
    st.mmio = mmio;
    st.hda_ready = 0;
    st.virtio_snd = 0;
    if mmio.is_valid() {
        if mmio.read_u32(0x00).unwrap_or(0) == 0x7472_6976 {
            st.virtio_snd = 1;
        } else {
            let _ = init_hda_controller(st);
        }
    }
    if token.irq_vector != 0 {
        let _ = KSVC.register_irq(
            token,
            token.irq_vector,
            audio_irq_handler,
            (st as *mut AudioCtrlState).cast::<c_void>(),
        );
    }
    PRIMARY_SLOT.store(slot_idx as u32, Ordering::Release);
    true
}

fn allocate_driver_handle_for_slot() -> Option<DriverHandle> {
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if SLOT_DRIVER_IDS[i].load(Ordering::Acquire) == INVALID_DRIVER_ID {
            let gen = SLOT_NEXT_GEN[i].load(Ordering::Acquire).max(1);
            return DriverHandle::encode(gen, i as u16);
        }
        i += 1;
    }
    None
}

fn bind_from_live_registry(reg: &LiveDeviceRegistry, bound: &mut i32) {
    if !reg.is_valid_header() {
        return;
    }
    let gen = (reg.generation_seq.load(Ordering::Acquire) as u32).max(1);
    for (idx, slot) in reg.slots_slice().iter().enumerate() {
        if slot.lifecycle == DeviceLifecycleState::Empty
            || slot.lifecycle == DeviceLifecycleState::Detached
            || slot.lifecycle == DeviceLifecycleState::Quarantined
        {
            continue;
        }
        if slot.class_code == PciClass::MULTIMEDIA
            && slot.bars[0].active != 0
            && slot.bars[0].is_io == 0
            && slot.bars[0].phys_addr != 0
        {
            let tok = CapabilityToken {
                slot_id: (idx as u32) + 1,
                generation: slot.slot_generation.max(gen),
                perms: CapPerm::MMIO_READ | CapPerm::MMIO_WRITE | CapPerm::DMA_SUBMIT | CapPerm::IRQ_WAIT,
                node_index: idx as u16,
                class: DeviceClass::Audio as u8,
                active: 1,
                mmio_base: slot.bars[0].phys_addr,
                mmio_size: slot.bars[0].size.max(0x1000),
                irq_vector: if slot.irq_line != 0 { slot.irq_line } else { slot.gsi },
                nonce: slot.nonce,
            };
            let slot_idx = (*bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_audio_controller_slot(slot_idx, &tok) {
                *bound = bound.saturating_add(1);
            }
        }
    }
}

fn adm_module_init_impl(
    prof_ptr: *const SavedHardwareProfile,
    svc_ptr: *const KernelServiceVTable,
) -> i32 {
    if prof_ptr.is_null() || svc_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    let svc_rc = KSVC.bind_vtable(svc_ptr);
    if svc_rc != AbiStatus::Ok as i32 {
        return svc_rc;
    }
    DRV_DMA_ALLOC.attach_vtable(svc_ptr);

    // SAFETY: Caller supplies a valid sealed `SavedHardwareProfile`.
    let prof = unsafe { &*prof_ptr };
    let prof_rc = prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>());
    if prof_rc != AbiStatus::Ok as i32 {
        return prof_rc;
    }

    let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
    let mut bound = 0i32;
    let mut i = 0usize;
    while i < ncnt {
        let node = &prof.nodes[i];
        let is_audio = node_matches_class(
            node,
            PciClass::MULTIMEDIA,
            PciClass::AUDIO_HDA_SUB,
            PciClass::WILDCARD,
        ) || node_matches_class(
            node,
            PciClass::MULTIMEDIA,
            PciClass::AUDIO_AC97_SUB,
            PciClass::WILDCARD,
        ) || node.logical_class == DeviceClass::Audio;
        if is_audio {
            let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
            if bind_audio_controller_slot(slot_idx, &node.cap) {
                bound = bound.saturating_add(1);
            }
        }
        i += 1;
    }

    if bound > 0 && !AUDIO_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: Populating `AUDIO_OPS` power hook prior to subsystem registration.
        unsafe { (*AUDIO_OPS.0.get()).set_power_hook(audio_on_power_state_change) };
        let ops_ref: &'static AudioDeviceOps = unsafe { &*AUDIO_OPS.0.get() };
        let _ = KSVC.register_subsystem(SubsystemKind::Audio, ops_ref);
        let _ = KSVC.klog(
            KlogLevel::INFO,
            b"[audio_hda.adm] Bound class 0x04 audio controller & registered AudioDeviceOps.",
        );
    }
    bound
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn adm_module_init(
    prof_ptr: *const SavedHardwareProfile,
    svc_ptr: *const KernelServiceVTable,
) -> i32 {
    adm_module_init_impl(prof_ptr, svc_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn adm_module_init(
    prof_ptr: *const SavedHardwareProfile,
    svc_ptr: *const KernelServiceVTable,
) -> i32 {
    adm_module_init_impl(prof_ptr, svc_ptr)
}

fn abanto_drv_audio_entry_impl(req_ptr: *mut DriverAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `DriverAbiRequest` across C/SysV ABI.
    let req = unsafe { &mut *req_ptr };
    let abi_rc = req.validate_abi();
    if abi_rc != AbiStatus::Ok as i32 {
        req.result = abi_rc;
        return abi_rc;
    }

    if req.op == DriverAbiOp::InitWithServices as u32 {
        if req.buf_ptr.is_null()
            || (req.buf_len as usize) < core::mem::size_of::<KernelServiceVTable>()
        {
            req.result = AbiStatus::StructSizeMismatch as i32;
            return req.result;
        }
        let svc_ptr = req.buf_ptr.cast::<KernelServiceVTable>();
        let mut rc = adm_module_init_impl(req.profile_ptr, svc_ptr);
        if rc == 0 && !req.live_registry_ptr.is_null() {
            // SAFETY: Kernel passed valid `LiveDeviceRegistry` pointer.
            let reg = unsafe { &*req.live_registry_ptr };
            let mut extra = 0i32;
            bind_from_live_registry(reg, &mut extra);
            if extra > 0 && !AUDIO_REGISTERED.swap(true, Ordering::AcqRel) {
                unsafe { (*AUDIO_OPS.0.get()).set_power_hook(audio_on_power_state_change) };
                let ops_ref: &'static AudioDeviceOps = unsafe { &*AUDIO_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::Audio, ops_ref);
            }
            rc = extra;
        }
        if rc >= 0 {
            req.bound_count = rc as u32;
            req.result = AbiStatus::Ok as i32;
            return AbiStatus::Ok as i32;
        }
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::BindAll as u32 {
        let mut bound = 0i32;
        if !req.live_registry_ptr.is_null() {
            // SAFETY: Kernel passed valid `LiveDeviceRegistry` pointer.
            let reg = unsafe { &*req.live_registry_ptr };
            bind_from_live_registry(reg, &mut bound);
        }
        if bound == 0 {
            if req.profile_ptr.is_null() {
                req.result = AbiStatus::MissingProfileOrCap as i32;
                return req.result;
            }
            // SAFETY: Caller passes a valid sealed `SavedHardwareProfile`.
            let prof = unsafe { &*req.profile_ptr };
            let prof_rc = prof.verify_abi(core::mem::size_of::<SavedHardwareProfile>());
            if prof_rc != AbiStatus::Ok as i32 {
                req.result = prof_rc;
                return prof_rc;
            }
            let ncnt = (prof.node_count as usize).min(MAX_HARDWARE_NODES);
            let mut i = 0usize;
            while i < ncnt {
                let node = &prof.nodes[i];
                let is_audio = node_matches_class(
                    node,
                    PciClass::MULTIMEDIA,
                    PciClass::WILDCARD,
                    PciClass::WILDCARD,
                ) || node.logical_class == DeviceClass::Audio;
                if is_audio {
                    let slot_idx = (bound as usize).min(MAX_DRIVER_SLOTS - 1);
                    if bind_audio_controller_slot(slot_idx, &node.cap) {
                        bound = bound.saturating_add(1);
                    }
                }
                i += 1;
            }
        }
        req.bound_count = bound.max(0) as u32;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    if req.op == DriverAbiOp::HotPlug as u32 {
        if req.hotplug.attached == 0 {
            let rc = adm_device_detach_impl(req.bound_count);
            req.result = rc;
            return rc;
        }
        let handle = if req.bound_count == INVALID_DRIVER_ID {
            let Some(h) = allocate_driver_handle_for_slot() else {
                req.result = AbiStatus::InvalidRingOrStorage as i32;
                return req.result;
            };
            req.bound_count = h.raw();
            h
        } else if let Some(h) = DriverHandle::from_raw(req.bound_count) {
            h
        } else {
            req.result = AbiStatus::NotFound as i32;
            return req.result;
        };
        let slot_idx = handle.slot_index() as usize;
        if slot_idx >= MAX_DRIVER_SLOTS {
            req.result = AbiStatus::NotFound as i32;
            return req.result;
        }
        if handle.generation() < SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
            req.result = AbiStatus::StaleHandle as i32;
            return req.result;
        }
        let ok = bind_audio_controller_slot(slot_idx, &req.hotplug.token);
        let rc = if ok {
            SLOT_DRIVER_IDS[slot_idx].store(handle.raw(), Ordering::Release);
            if handle.generation() > SLOT_NEXT_GEN[slot_idx].load(Ordering::Acquire) {
                SLOT_NEXT_GEN[slot_idx].store(handle.generation(), Ordering::Release);
            }
            if !AUDIO_REGISTERED.swap(true, Ordering::AcqRel) {
                // SAFETY: Populating `AUDIO_OPS` power hook prior to subsystem registration.
                unsafe { (*AUDIO_OPS.0.get()).set_power_hook(audio_on_power_state_change) };
                let ops_ref: &'static AudioDeviceOps = unsafe { &*AUDIO_OPS.0.get() };
                let _ = KSVC.register_subsystem(SubsystemKind::Audio, ops_ref);
            }
            AbiStatus::Ok as i32
        } else {
            AbiStatus::MissingProfileOrCap as i32
        };
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::Detach as u32 {
        let rc = adm_device_detach_impl(req.bound_count);
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::OnPowerStateChange as u32 {
        let rc = audio_on_power_state_change_impl(
            AUDIO_SLOTS.0.get().cast::<c_void>(),
            req.bound_count,
            (req.lba & 0xFFFF_FFFF) as u32,
            req.buf_len as u32,
        );
        req.result = rc;
        return rc;
    }

    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_drv_audio_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_audio_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drv_audio_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drv_audio_entry_impl(req_ptr)
}
