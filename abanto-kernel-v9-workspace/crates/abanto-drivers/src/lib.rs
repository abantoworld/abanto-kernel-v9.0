#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ABANTO Universal Hot-Loadable Driver Framework (`abanto-drivers.adm`).
//! Zero hardcoded MMIO addresses or vendor/device ID tables; binds exclusively
//! via generic class codes, `DriverSlotTable<MAX_DRIVER_SLOTS>`, and Ring-0 minted
//! `CapabilityToken` handles.

pub mod gpu_audio;
pub mod net_drv;
pub mod platform_conduit;
pub mod power;
pub mod storage;
pub mod usb_hid;

use abanto_abi::{
    ak_driver_base, driver_base::DriverSlotTable, node_matches_class, AbiStatus, Adm8Header,
    CapPerm, CapabilityToken, DeviceClass, DeviceEvent, DriverAbiEntryFn, DriverAbiOp,
    DriverAbiRequest, DriverDetachFn, DriverHandle, HotPlugEvent, HotPlugKind, IpcMessage,
    KernelServiceVTable, KlogLevel, OsAbiEntryFn, OsAbiOp, OsAbiRequest, PciClass, PowerAction,
    PowerActionFlags, PowerDeviceOps, PowerState, PowerStateChangeFn, SavedHardwareProfile,
    SpscRing, SubsystemKind, ABANTO_ABI_VERSION, ADM8_MAGIC, INVALID_DRIVER_ID, MAX_DRIVER_SLOTS,
    MAX_HARDWARE_NODES,
};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering};

ak_driver_base!();

const MAX_ADM_MODULES: usize = 16;

static DRIVER_SLOTS: DriverSlotTable<MAX_DRIVER_SLOTS> = DriverSlotTable::new();
static SLOT_DRIVER_IDS: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_LAST_DETACHED: [AtomicU32; MAX_DRIVER_SLOTS] =
    [const { AtomicU32::new(INVALID_DRIVER_ID) }; MAX_DRIVER_SLOTS];
static SLOT_NEXT_GEN: [AtomicU16; MAX_DRIVER_SLOTS] =
    [const { AtomicU16::new(1) }; MAX_DRIVER_SLOTS];
static SLOT_PORTS: [AtomicU16; MAX_DRIVER_SLOTS] = [const { AtomicU16::new(0) }; MAX_DRIVER_SLOTS];
static SLOT_CLASSES: [AtomicU8; MAX_DRIVER_SLOTS] = [const { AtomicU8::new(0) }; MAX_DRIVER_SLOTS];
static SLOT_POWER_HOOKS: [AtomicU64; MAX_DRIVER_SLOTS] = [const { AtomicU64::new(0) }; MAX_DRIVER_SLOTS];
static SLOT_POWER_CTXS: [AtomicU64; MAX_DRIVER_SLOTS] = [const { AtomicU64::new(0) }; MAX_DRIVER_SLOTS];

struct SyncPowerOps(UnsafeCell<PowerDeviceOps>);
// SAFETY: Initialized and updated sequentially by the unified driver power coordinator.
unsafe impl Sync for SyncPowerOps {}

static POWER_OPS: SyncPowerOps = SyncPowerOps(UnsafeCell::new(PowerDeviceOps {
    abi_version: ABANTO_ABI_VERSION,
    struct_size: core::mem::size_of::<PowerDeviceOps>() as u32,
    supported_actions: PowerActionFlags::ALL,
    flags: power::POWER_FLAG_FALLBACK_READY,
    acpi_rsdp_phys: 0,
    pm1a_cnt_blk: 0,
    pm1b_cnt_blk: 0,
    reset_reg_addr: 0,
    slp_typ_s5: 0,
    slp_typ_s3: 0,
    slp_typ_valid: 0,
    reset_addr_space: 0,
    reset_value: 0,
    psci_conduit: 0,
    trigger_power: power_ops_trigger,
    notify_drivers: power_ops_notify_drivers,
    on_power_state_change: power::power_driver_on_state_change,
    ctx: core::ptr::null_mut(),
    _reserved: [0; 4],
}));
static POWER_REGISTERED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct AdmModuleBinding {
    active: u8,
    class_code: u8,
    subclass: u8,
    _pad: u8,
    entry_addr: u64,
    detach_addr: u64,
}

impl AdmModuleBinding {
    const fn empty() -> Self {
        Self {
            active: 0,
            class_code: 0,
            subclass: 0xFF,
            _pad: 0,
            entry_addr: 0,
            detach_addr: 0,
        }
    }
}

struct SyncModuleRegistry(UnsafeCell<[AdmModuleBinding; MAX_ADM_MODULES]>);
// SAFETY: Managed sequentially by the driver coordinator in Ring-3 / boot init context.
unsafe impl Sync for SyncModuleRegistry {}

static ADM_MODULES: SyncModuleRegistry =
    SyncModuleRegistry(UnsafeCell::new([AdmModuleBinding::empty(); MAX_ADM_MODULES]));

fn class_info_from_token(tok: &CapabilityToken) -> (u8, u8) {
    if tok.class == DeviceClass::StorageNvme as u8
        || tok.class == DeviceClass::StorageAhci as u8
        || tok.class == DeviceClass::StorageUfs as u8
    {
        (PciClass::MASS_STORAGE, PciClass::WILDCARD)
    } else if tok.class == DeviceClass::UsbXhci as u8 {
        (PciClass::SERIAL_BUS, PciClass::SERIAL_USB_SUB)
    } else if tok.class == DeviceClass::UsbHid as u8 {
        (PciClass::INPUT, PciClass::WILDCARD)
    } else if tok.class == DeviceClass::I2cBus as u8 {
        (PciClass::SERIAL_BUS, PciClass::SERIAL_I2C_SUB)
    } else if tok.class == DeviceClass::NetworkEth as u8
        || tok.class == DeviceClass::NetworkWifi as u8
    {
        (PciClass::NETWORK, PciClass::WILDCARD)
    } else if tok.class == DeviceClass::DisplayGpu as u8 {
        (PciClass::DISPLAY, PciClass::WILDCARD)
    } else if tok.class == DeviceClass::Audio as u8 {
        (PciClass::MULTIMEDIA, PciClass::WILDCARD)
    } else {
        (0xFF, 0xFF)
    }
}

fn find_module_for_class(class_code: u8, subclass: u8) -> (u64, u64) {
    // SAFETY: Read-only scan of registered `.adm` driver module callbacks.
    let mods = unsafe { &*ADM_MODULES.0.get() };
    let mut i = 0usize;
    while i < MAX_ADM_MODULES {
        let m = &mods[i];
        if m.active != 0
            && (m.class_code == class_code || m.class_code == 0xFF)
            && (m.subclass == subclass || m.subclass == 0xFF || subclass == 0xFF)
        {
            return (m.entry_addr, m.detach_addr);
        }
        i += 1;
    }
    (0, 0)
}

fn abanto_drivers_register_module_impl(
    class_code: u8,
    subclass: u8,
    entry_addr: u64,
    detach_addr: u64,
) -> i32 {
    if entry_addr == 0 && detach_addr == 0 {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Coordinator updates module registry sequentially.
    let mods = unsafe { &mut *ADM_MODULES.0.get() };
    let mut i = 0usize;
    while i < MAX_ADM_MODULES {
        if mods[i].active != 0
            && mods[i].class_code == class_code
            && mods[i].subclass == subclass
        {
            mods[i].entry_addr = entry_addr;
            mods[i].detach_addr = detach_addr;
            return AbiStatus::Ok as i32;
        }
        i += 1;
    }
    let mut j = 0usize;
    while j < MAX_ADM_MODULES {
        if mods[j].active == 0 {
            mods[j] = AdmModuleBinding {
                active: 1,
                class_code,
                subclass,
                _pad: 0,
                entry_addr,
                detach_addr,
            };
            return AbiStatus::Ok as i32;
        }
        j += 1;
    }
    AbiStatus::InvalidRingOrStorage as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_drivers_register_module(
    class_code: u8,
    subclass: u8,
    entry_addr: u64,
    detach_addr: u64,
) -> i32 {
    abanto_drivers_register_module_impl(class_code, subclass, entry_addr, detach_addr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_drivers_register_module(
    class_code: u8,
    subclass: u8,
    entry_addr: u64,
    detach_addr: u64,
) -> i32 {
    abanto_drivers_register_module_impl(class_code, subclass, entry_addr, detach_addr)
}

fn abanto_drivers_register_power_hook_impl(
    driver_id: u32,
    hook_addr: u64,
    ctx_addr: u64,
) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };
    let idx = handle.slot_index() as usize;
    if idx >= MAX_DRIVER_SLOTS {
        return AbiStatus::NotFound as i32;
    }
    SLOT_POWER_HOOKS[idx].store(hook_addr, Ordering::Release);
    SLOT_POWER_CTXS[idx].store(ctx_addr, Ordering::Release);
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_drivers_register_power_hook(
    driver_id: u32,
    hook_addr: u64,
    ctx_addr: u64,
) -> i32 {
    abanto_drivers_register_power_hook_impl(driver_id, hook_addr, ctx_addr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_drivers_register_power_hook(
    driver_id: u32,
    hook_addr: u64,
    ctx_addr: u64,
) -> i32 {
    abanto_drivers_register_power_hook_impl(driver_id, hook_addr, ctx_addr)
}

fn dispatch_all_drivers_power_state_change(action: u32, target_state: u32) -> u32 {
    let mut notified = 0u32;
    let mut visited_entries = [0u64; MAX_ADM_MODULES];
    let mut visited_count = 0usize;

    let mut idx = 0usize;
    while idx < MAX_DRIVER_SLOTS {
        let driver_id = SLOT_DRIVER_IDS[idx].load(Ordering::Acquire);
        if driver_id != INVALID_DRIVER_ID {
            let hook_addr = SLOT_POWER_HOOKS[idx].load(Ordering::Acquire);
            if hook_addr != 0 {
                let ctx_ptr = SLOT_POWER_CTXS[idx].load(Ordering::Acquire) as usize as *mut c_void;
                // SAFETY: Registered C-ABI `PowerStateChangeFn` for this active dynamic `driver_id`.
                let hook: PowerStateChangeFn = unsafe { core::mem::transmute(hook_addr as usize) };
                let _ = hook(ctx_ptr, driver_id, action, target_state);
                notified = notified.saturating_add(1);
            } else if let Some(h) = DriverHandle::from_raw(driver_id) {
                if let Ok(info) = DRIVER_SLOTS.resolve(h) {
                    if info.mod_entry != 0 {
                        let mut sub = DriverAbiRequest::empty();
                        sub.op = DriverAbiOp::OnPowerStateChange as u32;
                        sub.bound_count = driver_id;
                        sub.lba = action as u64;
                        sub.buf_len = target_state as u64;
                        sub.token = info.token;
                        // SAFETY: Registered C-ABI `DriverAbiEntryFn` for this slot's `.adm` module.
                        let entry_fn: DriverAbiEntryFn =
                            unsafe { core::mem::transmute(info.mod_entry as usize) };
                        let _ = entry_fn(&mut sub);
                        if visited_count < MAX_ADM_MODULES {
                            visited_entries[visited_count] = info.mod_entry;
                            visited_count += 1;
                        }
                        notified = notified.saturating_add(1);
                    }
                }
            }
        }
        idx += 1;
    }

    // Also notify any registered `.adm` module classes not directly attached via `SLOT_DRIVER_IDS`.
    // SAFETY: Sequential scan of registered `.adm` modules during power transition.
    let mods = unsafe { &*ADM_MODULES.0.get() };
    let mut mi = 0usize;
    while mi < MAX_ADM_MODULES {
        let m = &mods[mi];
        if m.active != 0 && m.entry_addr != 0 {
            let mut seen = false;
            let mut vi = 0usize;
            while vi < visited_count {
                if visited_entries[vi] == m.entry_addr {
                    seen = true;
                    break;
                }
                vi += 1;
            }
            if !seen {
                let mut sub = DriverAbiRequest::empty();
                sub.op = DriverAbiOp::OnPowerStateChange as u32;
                sub.bound_count = INVALID_DRIVER_ID;
                sub.lba = action as u64;
                sub.buf_len = target_state as u64;
                // SAFETY: Registered `.adm` module entry function.
                let entry_fn: DriverAbiEntryFn =
                    unsafe { core::mem::transmute(m.entry_addr as usize) };
                let _ = entry_fn(&mut sub);
                notified = notified.saturating_add(1);
            }
        }
        mi += 1;
    }

    // Flush internal universal fallback device classes & power controller state.
    let _ = storage::storage_on_power_state_change(core::ptr::null_mut(), 0, action, target_state);
    let _ = usb_hid::usb_hid_on_power_state_change(core::ptr::null_mut(), 0, action, target_state);
    let _ = net_drv::net_drv_on_power_state_change(core::ptr::null_mut(), 0, action, target_state);
    let _ = gpu_audio::gpu_audio_on_power_state_change(core::ptr::null_mut(), 0, action, target_state);
    let _ = power::power_driver_on_state_change(core::ptr::null_mut(), 0, action, target_state);
    notified.saturating_add(5)
}

fn power_ops_notify_drivers_impl(_ctx: *mut c_void, action: u32, target_state: u32) -> i32 {
    let _ = dispatch_all_drivers_power_state_change(action, target_state);
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn power_ops_notify_drivers(ctx: *mut c_void, action: u32, target_state: u32) -> i32 {
    power_ops_notify_drivers_impl(ctx, action, target_state)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn power_ops_notify_drivers(ctx: *mut c_void, action: u32, target_state: u32) -> i32 {
    power_ops_notify_drivers_impl(ctx, action, target_state)
}

fn power_ops_trigger_impl(
    _ctx: *mut c_void,
    action: u32,
    acpi_rsdp_or_dtb: u64,
    flags: u32,
) -> i32 {
    let Some(act) = PowerAction::from_u32(action) else {
        return AbiStatus::UnsupportedOp as i32;
    };
    // SAFETY: Unified power coordinator serializes access to `POWER_OPS`.
    let ops = unsafe { &mut *POWER_OPS.0.get() };
    power::execute_power_action(
        act,
        acpi_rsdp_or_dtb,
        flags,
        dispatch_all_drivers_power_state_change,
        ops,
    )
}

#[cfg(target_arch = "x86_64")]
extern "sysv64" fn power_ops_trigger(
    ctx: *mut c_void,
    action: u32,
    acpi_rsdp_or_dtb: u64,
    flags: u32,
) -> i32 {
    power_ops_trigger_impl(ctx, action, acpi_rsdp_or_dtb, flags)
}
#[cfg(not(target_arch = "x86_64"))]
extern "C" fn power_ops_trigger(
    ctx: *mut c_void,
    action: u32,
    acpi_rsdp_or_dtb: u64,
    flags: u32,
) -> i32 {
    power_ops_trigger_impl(ctx, action, acpi_rsdp_or_dtb, flags)
}

fn abanto_drivers_register_uefi_reset_impl(fn_addr: u64) -> i32 {
    platform_conduit::register_uefi_reset_system(fn_addr);
    AbiStatus::Ok as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_drivers_register_uefi_reset(fn_addr: u64) -> i32 {
    abanto_drivers_register_uefi_reset_impl(fn_addr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_drivers_register_uefi_reset(fn_addr: u64) -> i32 {
    abanto_drivers_register_uefi_reset_impl(fn_addr)
}

fn adm_power_transition_impl(action: u32, acpi_rsdp_or_dtb: u64) -> i32 {
    power_ops_trigger_impl(core::ptr::null_mut(), action, acpi_rsdp_or_dtb, 0)
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn adm_power_transition(action: u32, acpi_rsdp_or_dtb: u64) -> i32 {
    adm_power_transition_impl(action, acpi_rsdp_or_dtb)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn adm_power_transition(action: u32, acpi_rsdp_or_dtb: u64) -> i32 {
    adm_power_transition_impl(action, acpi_rsdp_or_dtb)
}

fn push_device_event(
    ring_ptr: *const SpscRing<IpcMessage, 64>,
    event: DeviceEvent,
    token: &CapabilityToken,
) {
    if ring_ptr.is_null() {
        return;
    }
    // SAFETY: Caller passes an initialized `SpscRing<IpcMessage, 64>`.
    let ring = unsafe { &*ring_ptr };
    let _ = ring.push(event.to_ipc_message(*token));
}

fn detach_slot_internal(
    driver_id: u32,
    hid_ring: *const SpscRing<IpcMessage, 64>,
    token_hint: &CapabilityToken,
) -> i32 {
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
            let prev_min = SLOT_NEXT_GEN[idx].load(Ordering::Acquire);
            if next_gen > prev_min || handle.generation() == u16::MAX {
                SLOT_NEXT_GEN[idx].store(next_gen, Ordering::Release);
            }
            SLOT_PORTS[idx].store(0, Ordering::Release);
            SLOT_CLASSES[idx].store(0, Ordering::Release);
            SLOT_POWER_HOOKS[idx].store(0, Ordering::Release);
            SLOT_POWER_CTXS[idx].store(0, Ordering::Release);

            let mut ev_token = *token_hint;
            if let Ok(info) = DRIVER_SLOTS.detach(handle) {
                if ev_token.active == 0 {
                    ev_token = info.token;
                }
                if info.detach_entry != 0 {
                    // SAFETY: Registered C-ABI `DriverDetachFn` callback for this slot's module.
                    let detach_fn: DriverDetachFn =
                        unsafe { core::mem::transmute(info.detach_entry as usize) };
                    let _ = detach_fn(driver_id);
                } else if info.mod_entry != 0 {
                    let mut sub = DriverAbiRequest::empty();
                    sub.op = DriverAbiOp::Detach as u32;
                    sub.bound_count = driver_id;
                    sub.token = info.token;
                    sub.hotplug = HotPlugEvent {
                        kind: HotPlugKind::DeviceRemoved,
                        attached: 0,
                        port_id: info.port_or_bus_id,
                        generation: next_gen as u32,
                        token: info.token,
                    };
                    // SAFETY: Registered C-ABI `DriverAbiEntryFn` callback for this slot's module.
                    let entry_fn: DriverAbiEntryFn =
                        unsafe { core::mem::transmute(info.mod_entry as usize) };
                    let _ = entry_fn(&mut sub);
                }
            }

            let mut any_active = false;
            let mut k = 0usize;
            while k < MAX_DRIVER_SLOTS {
                if SLOT_DRIVER_IDS[k].load(Ordering::Acquire) != INVALID_DRIVER_ID {
                    any_active = true;
                    break;
                }
                k += 1;
            }
            if !any_active {
                usb_hid::reset_hotplug_state();
            }

            push_device_event(hid_ring, DeviceEvent::Removed { driver_id }, &ev_token);
            let _ = KSVC.klog(
                KlogLevel::INFO,
                b"[abanto-drivers.adm] Detached dynamic driver handle.",
            );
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
    detach_slot_internal(driver_id, core::ptr::null(), &CapabilityToken::empty())
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn adm_device_detach(driver_id: u32) -> i32 {
    detach_slot_internal(driver_id, core::ptr::null(), &CapabilityToken::empty())
}

#[no_mangle]
#[link_section = ".adm_header"]
pub static ADM8_BUNDLE_HEADER: Adm8Header = Adm8Header {
    magic: ADM8_MAGIC,
    abi_version: ABANTO_ABI_VERSION,
    class_match: 0xFF, // wildcard universal bundle
    subclass_match: 0xFF,
    prog_if_match: 0xFF,
    flags: 0x01, // hot-loadable
    reserved: 0,
    init_offset: 0,
    hotplug_offset: 0,
    irq_offset: 0,
    crc32: 0,
    name: *b"abanto-drivers-v9.0\0",
};

fn bind_node_generic(tok: &CapabilityToken, class_code: u8, subclass: u8, prog_if: u8) -> i32 {
    if tok.active == 0 {
        return AbiStatus::MissingProfileOrCap as i32;
    }
    let class = tok.class;
    if class == DeviceClass::StorageNvme as u8
        || class == DeviceClass::StorageAhci as u8
        || class == DeviceClass::StorageUfs as u8
        || class_code == PciClass::MASS_STORAGE
    {
        return storage::bind(tok);
    }
    if class == DeviceClass::UsbXhci as u8
        || class == DeviceClass::UsbHid as u8
        || (class_code == PciClass::SERIAL_BUS && subclass == PciClass::SERIAL_USB_SUB)
        || class_code == 0x09
    {
        return usb_hid::bind(tok);
    }
    if class == DeviceClass::NetworkEth as u8
        || class == DeviceClass::NetworkWifi as u8
        || class_code == PciClass::NETWORK
    {
        return net_drv::bind(tok);
    }
    if class == DeviceClass::DisplayGpu as u8
        || class == DeviceClass::Audio as u8
        || class_code == PciClass::DISPLAY
        || class_code == PciClass::MULTIMEDIA
    {
        return gpu_audio::bind(tok);
    }
    let _ = prog_if;
    // Wildcard ADM8 class-code auto-binder for bridges, I2C, INTC, Timer, and future classes
    if tok.has_perm(CapPerm::MMIO_READ) {
        AbiStatus::Ok as i32
    } else {
        AbiStatus::MissingProfileOrCap as i32
    }
}

fn attach_hotplug_internal(req: &mut DriverAbiRequest) -> i32 {
    let hp = req.hotplug;
    let (pci_class, pci_subclass) = class_info_from_token(&hp.token);
    let (mod_entry, detach_entry) = find_module_for_class(pci_class, pci_subclass);

    let handle = if req.bound_count == INVALID_DRIVER_ID {
        match DRIVER_SLOTS.allocate(
            pci_class,
            pci_subclass,
            0xFF,
            hp.port_id,
            mod_entry,
            detach_entry,
            hp.token,
        ) {
            Ok(h) => {
                req.bound_count = h.raw();
                h
            }
            Err(e) => return e as i32,
        }
    } else {
        let Some(h) = DriverHandle::from_raw(req.bound_count) else {
            return AbiStatus::NotFound as i32;
        };
        let idx = h.slot_index() as usize;
        if idx >= MAX_DRIVER_SLOTS {
            return AbiStatus::NotFound as i32;
        }
        if h.generation() < SLOT_NEXT_GEN[idx].load(Ordering::Acquire) {
            return AbiStatus::StaleHandle as i32;
        }
        if let Err(e) = DRIVER_SLOTS.sync_external(
            h,
            pci_class,
            pci_subclass,
            0xFF,
            hp.port_id,
            mod_entry,
            detach_entry,
            hp.token,
        ) {
            return e as i32;
        }
        h
    };

    let idx = handle.slot_index() as usize;
    let bind_rc = if mod_entry != 0 {
        let mut sub = DriverAbiRequest {
            abi_version: ABANTO_ABI_VERSION,
            op: DriverAbiOp::HotPlug as u32,
            result: 0,
            bound_count: handle.raw(),
            lba: req.lba,
            buf_len: req.buf_len,
            token: hp.token,
            hotplug: hp,
            profile_ptr: req.profile_ptr,
            hid_ring: req.hid_ring,
            buf_ptr: req.buf_ptr,
            struct_size: core::mem::size_of::<DriverAbiRequest>() as u32,
            _reserved: 0,
            live_registry_ptr: req.live_registry_ptr,
        };
        // SAFETY: Registered C-ABI `DriverAbiEntryFn` for the matching `.adm` module.
        let entry_fn: DriverAbiEntryFn = unsafe { core::mem::transmute(mod_entry as usize) };
        let rc = entry_fn(&mut sub);
        if rc < 0 { rc } else { sub.result }
    } else {
        abanto_driver_dispatch_hotplug_impl(&req.hotplug as *const HotPlugEvent)
    };

    if bind_rc != AbiStatus::Ok as i32 {
        let _ = DRIVER_SLOTS.detach(handle);
        return bind_rc;
    }

    SLOT_DRIVER_IDS[idx].store(handle.raw(), Ordering::Release);
    SLOT_PORTS[idx].store(hp.port_id, Ordering::Release);
    SLOT_CLASSES[idx].store(hp.token.class, Ordering::Release);
    if handle.generation() > SLOT_NEXT_GEN[idx].load(Ordering::Acquire) {
        SLOT_NEXT_GEN[idx].store(handle.generation(), Ordering::Release);
    }

    let event_class = if pci_class != 0xFF { pci_class } else { hp.token.class };
    push_device_event(
        req.hid_ring,
        DeviceEvent::Added {
            driver_id: handle.raw(),
            class_code: event_class,
        },
        &hp.token,
    );
    AbiStatus::Ok as i32
}

/// Active ring-draining coordinator inside `abanto-drivers`: drains `DRIVER_HOTPLUG_RING`,
/// allocates/detaches `DriverHandle` slots via `DRIVER_SLOTS`, invokes matching `.adm` modules,
/// broadcasts `DeviceEvent` to `GUI_EVENT_RING`, and signals `abanto-os.aos` (`HotPlugNotify`).
fn abanto_drivers_drain_hotplug_ring_impl(
    hotplug_ring_ptr: *const SpscRing<HotPlugEvent, 64>,
    gui_ring_ptr: *const SpscRing<IpcMessage, 64>,
    os_entry_addr: u64,
    profile_ptr: *const SavedHardwareProfile,
) -> u32 {
    if hotplug_ring_ptr.is_null() {
        return 0;
    }
    // SAFETY: Caller provides a valid initialized `SpscRing<HotPlugEvent, 64>`.
    let ring = unsafe { &*hotplug_ring_ptr };
    let mut processed = 0u32;

    while let Some(ev) = ring.pop() {
        if ev.attached != 0 {
            let mut req = DriverAbiRequest::empty();
            req.op = DriverAbiOp::HotPlug as u32;
            req.bound_count = INVALID_DRIVER_ID;
            req.token = ev.token;
            req.hotplug = ev;
            req.profile_ptr = profile_ptr;
            req.hid_ring = gui_ring_ptr;
            let rc = attach_hotplug_internal(&mut req);
            if rc == AbiStatus::Ok as i32 && os_entry_addr != 0 {
                let (cls, _) = class_info_from_token(&ev.token);
                let mut os_req = OsAbiRequest::empty();
                os_req.op = OsAbiOp::HotPlugNotify as u32;
                os_req.afs24_generation = req.bound_count;
                os_req.active_procs = (1u32 << 8) | (cls as u32);
                os_req.storage_cap = ev.token;
                os_req.profile_ptr = profile_ptr;
                // SAFETY: Caller passes valid `OsAbiEntryFn` address.
                let os_fn: OsAbiEntryFn = unsafe { core::mem::transmute(os_entry_addr as usize) };
                let _ = os_fn(&mut os_req);
            }
        } else {
            let mut target_id = DRIVER_SLOTS
                .find_by_port(ev.port_id)
                .map(|h| h.raw())
                .unwrap_or(INVALID_DRIVER_ID);
            if target_id == INVALID_DRIVER_ID {
                let mut k = 0usize;
                while k < MAX_DRIVER_SLOTS {
                    if SLOT_PORTS[k].load(Ordering::Acquire) == ev.port_id {
                        let candidate = SLOT_DRIVER_IDS[k].load(Ordering::Acquire);
                        if candidate != INVALID_DRIVER_ID {
                            target_id = candidate;
                            break;
                        }
                    }
                    k += 1;
                }
            }
            if target_id != INVALID_DRIVER_ID {
                let rc = detach_slot_internal(target_id, gui_ring_ptr, &ev.token);
                if rc == AbiStatus::Ok as i32 && os_entry_addr != 0 {
                    let mut os_req = OsAbiRequest::empty();
                    os_req.op = OsAbiOp::HotPlugNotify as u32;
                    os_req.afs24_generation = target_id;
                    os_req.active_procs = 0;
                    os_req.storage_cap = ev.token;
                    os_req.profile_ptr = profile_ptr;
                    // SAFETY: Caller passes valid `OsAbiEntryFn` address.
                    let os_fn: OsAbiEntryFn =
                        unsafe { core::mem::transmute(os_entry_addr as usize) };
                    let _ = os_fn(&mut os_req);
                }
            }
        }
        processed = processed.saturating_add(1);
    }
    processed
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_drivers_drain_hotplug_ring(
    hotplug_ring_ptr: *const SpscRing<HotPlugEvent, 64>,
    gui_ring_ptr: *const SpscRing<IpcMessage, 64>,
    os_entry_addr: u64,
    profile_ptr: *const SavedHardwareProfile,
) -> u32 {
    abanto_drivers_drain_hotplug_ring_impl(hotplug_ring_ptr, gui_ring_ptr, os_entry_addr, profile_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_drivers_drain_hotplug_ring(
    hotplug_ring_ptr: *const SpscRing<HotPlugEvent, 64>,
    gui_ring_ptr: *const SpscRing<IpcMessage, 64>,
    os_entry_addr: u64,
    profile_ptr: *const SavedHardwareProfile,
) -> u32 {
    abanto_drivers_drain_hotplug_ring_impl(hotplug_ring_ptr, gui_ring_ptr, os_entry_addr, profile_ptr)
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
    // SAFETY: `KSVC.bind_vtable` already validated `svc_ptr` version and struct_size.
    let uefi_reset_addr = unsafe { (*svc_ptr)._reserved[0] };
    if uefi_reset_addr != 0 {
        platform_conduit::register_uefi_reset_system(uefi_reset_addr);
    }

    // SAFETY: Caller passes a valid sealed `SavedHardwareProfile`.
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
        if node_matches_class(node, PciClass::WILDCARD, PciClass::WILDCARD, PciClass::WILDCARD)
            && bind_node_generic(&node.cap, node.class_code, node.subclass, node.prog_if)
                == AbiStatus::Ok as i32
        {
            bound = bound.saturating_add(1);
        }
        i += 1;
    }
    if prof.ecam_base != 0 {
        platform_conduit::register_ecam_base(prof.ecam_base);
    }
    if !POWER_REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: `POWER_OPS` lives for `'static` and is populated before `register_subsystem`.
        let ops = unsafe { &mut *POWER_OPS.0.get() };
        power::init_platform_power(0, ops);
        let _ = KSVC.register_subsystem(SubsystemKind::Power, ops);
    }

    let _ = KSVC.klog(
        KlogLevel::INFO,
        b"[abanto-drivers.adm] Bound universal class + unified power driver bundle.",
    );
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

/// Standalone `ET_DYN` ELF64 PIE entry point invoked via Kernel->Driver ABI.
fn abanto_drivers_abi_entry_impl(req_ptr: *mut DriverAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes a valid `DriverAbiRequest` struct across C ABI.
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
        let rc = adm_module_init_impl(req.profile_ptr, svc_ptr);
        if rc >= 0 {
            req.bound_count = rc as u32;
            req.result = AbiStatus::Ok as i32;
            return AbiStatus::Ok as i32;
        }
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::BindAll as u32 {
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
        let mut bound = 0u32;
        let mut i = 0usize;
        while i < ncnt {
            let node = &prof.nodes[i];
            if node_matches_class(node, 0xFF, 0xFF, 0xFF)
                && bind_node_generic(&node.cap, node.class_code, node.subclass, node.prog_if)
                    == AbiStatus::Ok as i32
            {
                bound = bound.saturating_add(1);
            }
            i += 1;
        }
        req.bound_count = bound;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    if req.op == DriverAbiOp::HotPlug as u32 {
        if req.hotplug.attached == 0 {
            let target_id = if req.bound_count != INVALID_DRIVER_ID {
                req.bound_count
            } else {
                DRIVER_SLOTS
                    .find_by_port(req.hotplug.port_id)
                    .map(|h| h.raw())
                    .unwrap_or(INVALID_DRIVER_ID)
            };
            let rc = detach_slot_internal(target_id, req.hid_ring, &req.hotplug.token);
            req.result = rc;
            return rc;
        }
        let rc = attach_hotplug_internal(req);
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::Detach as u32 {
        let rc = detach_slot_internal(req.bound_count, req.hid_ring, &req.token);
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::PollHid as u32 {
        let pushed = usb_hid::poll_into_ring(&req.token, req.hid_ring, req.hotplug.generation);
        req.bound_count = pushed;
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }

    if req.op == DriverAbiOp::BlockWrite as u32 {
        let rc = storage::write_atomic_extent(
            &req.token,
            req.lba,
            req.buf_ptr,
            req.buf_len as usize,
        );
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::OnPowerStateChange as u32 {
        let action = (req.lba & 0xFFFF_FFFF) as u32;
        let target_state = if req.buf_len != 0 {
            req.buf_len as u32
        } else {
            PowerAction::from_u32(action)
                .map(|a| a.target_state() as u32)
                .unwrap_or(PowerState::Active as u32)
        };
        if req.bound_count == INVALID_DRIVER_ID {
            let notified = dispatch_all_drivers_power_state_change(action, target_state);
            req.bound_count = notified;
            req.result = AbiStatus::Ok as i32;
            return AbiStatus::Ok as i32;
        }
        let rc = power::power_driver_on_state_change(
            core::ptr::null_mut(),
            req.bound_count,
            action,
            target_state,
        );
        req.result = rc;
        return rc;
    }

    if req.op == DriverAbiOp::PowerTransition as u32 {
        let action = if (req.buf_len & 0xFFFF_FFFF) != 0 {
            (req.buf_len & 0xFFFF_FFFF) as u32
        } else if req.hotplug.generation != 0 {
            req.hotplug.generation
        } else {
            req.bound_count
        };
        let flags = ((req.buf_len >> 32) & 0xFFFF_FFFF) as u32;
        let rc = power_ops_trigger_impl(core::ptr::null_mut(), action, req.lba, flags);
        req.result = rc;
        return rc;
    }

    // Keep exported coordinator symbols reachable even under --gc-sections.
    let _reg_fn: u64 = abanto_drivers_register_module as usize as u64;
    let _reg_pw_fn: u64 = abanto_drivers_register_power_hook as usize as u64;
    let _reg_uefi_fn: u64 = abanto_drivers_register_uefi_reset as usize as u64;
    let _drain_fn: u64 = abanto_drivers_drain_hotplug_ring as usize as u64;
    let _pwr_fn: u64 = adm_power_transition as usize as u64;

    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_drivers_abi_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drivers_abi_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_drivers_abi_entry(req_ptr: *mut DriverAbiRequest) -> i32 {
    abanto_drivers_abi_entry_impl(req_ptr)
}

/// Dispatches a live hot-plug event received from Ring-0 SPSC ring to the matching driver.
fn abanto_driver_dispatch_hotplug_impl(ev_ptr: *const HotPlugEvent) -> i32 {
    if ev_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `HotPlugEvent` across the C/SysV ABI boundary.
    let ev = unsafe { &*ev_ptr };
    let (pci_class, pci_subclass) = class_info_from_token(&ev.token);
    bind_node_generic(&ev.token, pci_class, pci_subclass, 0xFF)
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_driver_dispatch_hotplug(ev_ptr: *const HotPlugEvent) -> i32 {
    abanto_driver_dispatch_hotplug_impl(ev_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_driver_dispatch_hotplug(ev_ptr: *const HotPlugEvent) -> i32 {
    abanto_driver_dispatch_hotplug_impl(ev_ptr)
}
