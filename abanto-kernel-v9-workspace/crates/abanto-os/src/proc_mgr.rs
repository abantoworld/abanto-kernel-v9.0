//! Process, Capability & Dynamic Hot-Plug Coordinator Manager (SMP-aware static tables, zero heap).

use crate::afs24;
use abanto_abi::{
    driver_base::DriverSlotTable, AbiStatus, AppAbiEntryFn, AppAbiOp, AppAbiRequest,
    CapabilityToken, DevIoctlRequest, DeviceEvent, DriverAbiEntryFn, DriverAbiOp, DriverAbiRequest,
    DriverHandle, HotPlugEvent, IpcMessage, OsAppEndpointDesc, OsHotPlugBridge, PowerAction,
    PowerState, SavedHardwareProfile, SpscRing, ABANTO_ABI_VERSION, ABI_OP_POWER_STATE,
    DEV_IOCTL_POWER, DEV_IOCTL_POWER_PREPARE, GUI_IPC_OP_POWER_EVENT, INVALID_DRIVER_ID,
    MAX_DRIVER_SLOTS,
};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

pub const MAX_PROCS: usize = 32;
pub const MAX_APP_ENDPOINTS: usize = 8;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProcRecord {
    pub pid: u16,
    pub active: u8,
    pub sandbox_tier: u8,
    pub core_affinity: u8,
    pub _pad: [u8; 3],
    pub cap: CapabilityToken,
}

impl ProcRecord {
    const fn empty() -> Self {
        Self {
            pid: 0,
            active: 0,
            sandbox_tier: 3,
            core_affinity: 0,
            _pad: [0; 3],
            cap: CapabilityToken::empty(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OsDriverRecord {
    pub driver_id: u32,
    pub last_detached_id: u32,
    pub next_gen: u16,
    pub class_code: u8,
    pub active: u8,
    pub port_or_bus_id: u16,
    pub _pad: [u8; 2],
    pub cap: CapabilityToken,
}

impl OsDriverRecord {
    const fn empty() -> Self {
        Self {
            driver_id: INVALID_DRIVER_ID,
            last_detached_id: INVALID_DRIVER_ID,
            next_gen: 1,
            class_code: 0,
            active: 0,
            port_or_bus_id: 0,
            _pad: [0; 2],
            cap: CapabilityToken::empty(),
        }
    }
}

struct ProcManagerState {
    cpu_count: u8,
    procs: [ProcRecord; MAX_PROCS],
    drivers: [OsDriverRecord; MAX_DRIVER_SLOTS],
    app_endpoints: [OsAppEndpointDesc; MAX_APP_ENDPOINTS],
}

struct ProcTable(UnsafeCell<ProcManagerState>);

// SAFETY: Serialized by Ring-3 process manager service.
unsafe impl Sync for ProcTable {}

static PROCS: ProcTable = ProcTable(UnsafeCell::new(ProcManagerState {
    cpu_count: 1,
    procs: [ProcRecord::empty(); MAX_PROCS],
    drivers: [OsDriverRecord::empty(); MAX_DRIVER_SLOTS],
    app_endpoints: [OsAppEndpointDesc::empty(); MAX_APP_ENDPOINTS],
}));

/// Authoritative OS-layer generation-tagged driver handle slot table (`MAX_DRIVER_SLOTS = 64`).
static OS_DRIVER_SLOTS: DriverSlotTable<MAX_DRIVER_SLOTS> = DriverSlotTable::new();

struct SyncBridge(UnsafeCell<OsHotPlugBridge>);
// SAFETY: Managed sequentially by OS service coordinator in Ring-3.
unsafe impl Sync for SyncBridge {}

static HOTPLUG_BRIDGE: SyncBridge = SyncBridge(UnsafeCell::new(OsHotPlugBridge::empty()));
static BRIDGE_BOUND: AtomicBool = AtomicBool::new(false);
static LAST_HOTPLUG_GEN: AtomicU32 = AtomicU32::new(1);
static LAST_POWER_STATE: AtomicU32 = AtomicU32::new(PowerState::Active as u32);
static LAST_POWER_ACTION: AtomicU32 = AtomicU32::new(0);

pub fn init_with_cores(cpu_count: u8) {
    // SAFETY: Initialization path.
    let st = unsafe { &mut *PROCS.0.get() };
    st.cpu_count = cpu_count.max(1);
    st.procs = [ProcRecord::empty(); MAX_PROCS];
    st.drivers = [OsDriverRecord::empty(); MAX_DRIVER_SLOTS];
}

pub fn init() {
    init_with_cores(1);
}

pub fn register_process(pid: u16, cap: CapabilityToken) -> bool {
    register_process_on_core(pid, 3, 0, cap)
}

pub fn register_process_on_core(
    pid: u16,
    sandbox_tier: u8,
    core_affinity: u8,
    cap: CapabilityToken,
) -> bool {
    // SAFETY: Process registration.
    let st = unsafe { &mut *PROCS.0.get() };
    let aff = core_affinity % st.cpu_count.max(1);
    let mut i = 0;
    while i < MAX_PROCS {
        if st.procs[i].active != 0 && st.procs[i].pid == pid {
            st.procs[i] = ProcRecord {
                pid,
                active: 1,
                sandbox_tier,
                core_affinity: aff,
                _pad: [0; 3],
                cap,
            };
            return true;
        }
        if st.procs[i].active == 0 {
            st.procs[i] = ProcRecord {
                pid,
                active: 1,
                sandbox_tier,
                core_affinity: aff,
                _pad: [0; 3],
                cap,
            };
            return true;
        }
        i += 1;
    }
    false
}

pub fn active_count() -> u32 {
    // SAFETY: Read-only scan of process table.
    let st = unsafe { &*PROCS.0.get() };
    let mut count = 0u32;
    let mut i = 0usize;
    while i < MAX_PROCS {
        if st.procs[i].active != 0 {
            count += 1;
        }
        i += 1;
    }
    count
}

pub fn register_app_endpoint(desc: &OsAppEndpointDesc) -> i32 {
    if desc.entry_addr == 0 || desc.pid == 0 {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Single OS service context managing fixed-size Ring-3 app endpoints.
    let st = unsafe { &mut *PROCS.0.get() };
    let mut i = 0usize;
    while i < MAX_APP_ENDPOINTS {
        if st.app_endpoints[i].active != 0 && st.app_endpoints[i].pid == desc.pid {
            st.app_endpoints[i] = *desc;
            st.app_endpoints[i].active = 1;
            return AbiStatus::Ok as i32;
        }
        i += 1;
    }
    let mut j = 0usize;
    while j < MAX_APP_ENDPOINTS {
        if st.app_endpoints[j].active == 0 {
            st.app_endpoints[j] = *desc;
            st.app_endpoints[j].active = 1;
            return AbiStatus::Ok as i32;
        }
        j += 1;
    }
    AbiStatus::InvalidRingOrStorage as i32
}

pub fn bind_hotplug_bridge(bridge: &OsHotPlugBridge) -> i32 {
    let abi_rc = bridge.validate_abi();
    if abi_rc != AbiStatus::Ok as i32 {
        return abi_rc;
    }
    // SAFETY: Single OS service coordinator binding hot-plug ring bridge.
    unsafe { *HOTPLUG_BRIDGE.0.get() = *bridge };
    BRIDGE_BOUND.store(true, Ordering::Release);
    AbiStatus::Ok as i32
}

pub fn register_hotplug_driver(driver_id: u32, class_code: u8, cap: CapabilityToken) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };
    let idx = handle.slot_index() as usize;
    if idx >= MAX_DRIVER_SLOTS {
        return AbiStatus::NotFound as i32;
    }
    // SAFETY: Single OS service context managing fixed-size driver table.
    let st = unsafe { &mut *PROCS.0.get() };
    let rec = &mut st.drivers[idx];
    if handle.generation() < rec.next_gen {
        return AbiStatus::StaleHandle as i32;
    }
    if let Err(e) = OS_DRIVER_SLOTS.sync_external(
        handle,
        class_code,
        0xFF,
        0xFF,
        cap.slot_id as u16,
        0,
        0,
        cap,
    ) {
        return e as i32;
    }
    rec.driver_id = driver_id;
    rec.class_code = class_code;
    rec.active = 1;
    rec.port_or_bus_id = cap.slot_id as u16;
    rec.cap = cap;
    if handle.generation() > rec.next_gen {
        rec.next_gen = handle.generation();
    }
    LAST_HOTPLUG_GEN.store(handle.generation() as u32, Ordering::Release);
    AbiStatus::Ok as i32
}

pub fn detach_hotplug_driver(driver_id: u32) -> i32 {
    let Some(handle) = DriverHandle::from_raw(driver_id) else {
        return AbiStatus::NotFound as i32;
    };
    let idx = handle.slot_index() as usize;
    if idx >= MAX_DRIVER_SLOTS {
        return AbiStatus::NotFound as i32;
    }
    // SAFETY: Single OS service context managing fixed-size driver table.
    let st = unsafe { &mut *PROCS.0.get() };
    let rec = &mut st.drivers[idx];
    if rec.active != 0 {
        if rec.driver_id == driver_id {
            let _ = OS_DRIVER_SLOTS.detach(handle);
            rec.last_detached_id = driver_id;
            rec.driver_id = INVALID_DRIVER_ID;
            rec.class_code = 0;
            rec.active = 0;
            rec.port_or_bus_id = 0;
            rec.cap = CapabilityToken::empty();
            let next_gen = if handle.generation() == u16::MAX {
                1
            } else {
                handle.generation() + 1
            };
            if next_gen > rec.next_gen || handle.generation() == u16::MAX {
                rec.next_gen = next_gen;
            }
            return AbiStatus::Ok as i32;
        }
        return AbiStatus::StaleHandle as i32;
    }
    if rec.last_detached_id == driver_id || handle.generation() < rec.next_gen {
        AbiStatus::StaleHandle as i32
    } else {
        AbiStatus::NotFound as i32
    }
}

pub fn active_driver_count() -> u32 {
    let slot_cnt = OS_DRIVER_SLOTS.active_count();
    if slot_cnt > 0 {
        return slot_cnt;
    }
    // SAFETY: Read-only scan of fixed OS driver registry.
    let st = unsafe { &*PROCS.0.get() };
    let mut count = 0u32;
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        if st.drivers[i].active != 0 {
            count = count.saturating_add(1);
        }
        i += 1;
    }
    count
}

fn find_driver_handle_for_port(port_id: u16) -> Option<DriverHandle> {
    if let Some(h) = OS_DRIVER_SLOTS.find_by_port(port_id) {
        return Some(h);
    }
    // SAFETY: Read-only scan of fixed OS driver registry.
    let st = unsafe { &*PROCS.0.get() };
    let mut i = 0usize;
    while i < MAX_DRIVER_SLOTS {
        let rec = &st.drivers[i];
        if rec.active != 0 && rec.port_or_bus_id == port_id {
            if let Some(h) = DriverHandle::from_raw(rec.driver_id) {
                return Some(h);
            }
        }
        i += 1;
    }
    None
}

pub fn broadcast_hotplug_to_gui_and_apps(
    event: DeviceEvent,
    token: CapabilityToken,
    generation: u32,
    use_bound_gui_ring: bool,
) {
    let (driver_id, attached, class_code) = match event {
        DeviceEvent::Added { driver_id, class_code } => (driver_id, 1u8, class_code),
        DeviceEvent::Removed { driver_id } => (driver_id, 0u8, 0u8),
    };

    // SAFETY: Reading bound hot-plug bridge metadata cleanly.
    let bridge = unsafe { *HOTPLUG_BRIDGE.0.get() };
    if use_bound_gui_ring && BRIDGE_BOUND.load(Ordering::Acquire) && !bridge.gui_event_ring.is_null()
    {
        // SAFETY: Caller bound an initialized `SpscRing<IpcMessage, 64>` for `asutra-gui.aui`.
        let gui_ring = unsafe { &*bridge.gui_event_ring };
        let _ = gui_ring.push(event.to_ipc_message(token));
    }

    // Forward `AppAbiOp::DeviceHotPlug` to active Ring-3 `.aep` applications (`firefox`, `terminal`, `filemanager`).
    // SAFETY: Read-only copy of fixed-size `.aep` endpoint descriptors.
    let endpoints = unsafe { (*PROCS.0.get()).app_endpoints };
    let mut i = 0usize;
    while i < MAX_APP_ENDPOINTS {
        let ep = &endpoints[i];
        if ep.active != 0 && ep.entry_addr != 0 {
            let mut req = AppAbiRequest::empty();
            req.op = AppAbiOp::DeviceHotPlug as u32;
            req.flags = ((class_code as u32) << 8) | (attached as u32);
            req.theme_id = driver_id;
            req.surface = ep.surface;
            req.telemetry = bridge.telemetry_ptr;
            req.vfs = bridge.vfs_ptr;
            // SAFETY: Registered C-ABI `.aep` entry point callback.
            let entry_fn: AppAbiEntryFn = unsafe { core::mem::transmute(ep.entry_addr as usize) };
            let _ = entry_fn(&mut req);
            let _ = generation;
        }
        i += 1;
    }
}

fn process_hotplug_event(ev: &HotPlugEvent, bridge: &OsHotPlugBridge) -> bool {
    let class_code = ev.token.class;
    if ev.attached != 0 {
        let Ok(handle) = OS_DRIVER_SLOTS.allocate(
            class_code,
            0xFF,
            0xFF,
            ev.port_id,
            bridge.driver_entry_addr,
            0,
            ev.token,
        ) else {
            return false;
        };

        if bridge.driver_entry_addr != 0 {
            let mut drv_req = DriverAbiRequest::empty();
            drv_req.op = DriverAbiOp::HotPlug as u32;
            drv_req.bound_count = handle.raw();
            drv_req.token = ev.token;
            drv_req.hotplug = *ev;
            drv_req.profile_ptr = bridge.profile_ptr;
            drv_req.hid_ring = bridge.gui_event_ring;
            // SAFETY: Bound C-ABI `.adm` driver dispatcher callback.
            let drv_fn: DriverAbiEntryFn =
                unsafe { core::mem::transmute(bridge.driver_entry_addr as usize) };
            let rc = drv_fn(&mut drv_req);
            if rc < 0 || drv_req.result < 0 {
                let _ = OS_DRIVER_SLOTS.detach(handle);
                return false;
            }
        }

        let idx = handle.slot_index() as usize;
        if idx < MAX_DRIVER_SLOTS {
            // SAFETY: Single OS coordinator updating slot mirror record.
            let st = unsafe { &mut *PROCS.0.get() };
            let rec = &mut st.drivers[idx];
            rec.driver_id = handle.raw();
            rec.class_code = class_code;
            rec.active = 1;
            rec.port_or_bus_id = ev.port_id;
            rec.cap = ev.token;
            if handle.generation() > rec.next_gen {
                rec.next_gen = handle.generation();
            }
        }
        let gen = LAST_HOTPLUG_GEN.fetch_add(1, Ordering::AcqRel).max(1);
        broadcast_hotplug_to_gui_and_apps(
            DeviceEvent::Added {
                driver_id: handle.raw(),
                class_code,
            },
            ev.token,
            gen,
            true,
        );
        return true;
    }

    let Some(handle) = find_driver_handle_for_port(ev.port_id) else {
        return false;
    };
    let Ok(info) = OS_DRIVER_SLOTS.detach(handle) else {
        return false;
    };

    if bridge.driver_entry_addr != 0 {
        let mut drv_req = DriverAbiRequest::empty();
        drv_req.op = DriverAbiOp::Detach as u32;
        drv_req.bound_count = handle.raw();
        drv_req.token = info.token;
        drv_req.hotplug = *ev;
        drv_req.profile_ptr = bridge.profile_ptr;
        drv_req.hid_ring = bridge.gui_event_ring;
        // SAFETY: Bound C-ABI `.adm` driver dispatcher callback.
        let drv_fn: DriverAbiEntryFn =
            unsafe { core::mem::transmute(bridge.driver_entry_addr as usize) };
        let _ = drv_fn(&mut drv_req);
    }

    let idx = handle.slot_index() as usize;
    if idx < MAX_DRIVER_SLOTS {
        // SAFETY: Single OS coordinator advancing slot generation on removal.
        let st = unsafe { &mut *PROCS.0.get() };
        let rec = &mut st.drivers[idx];
        rec.last_detached_id = handle.raw();
        rec.driver_id = INVALID_DRIVER_ID;
        rec.class_code = 0;
        rec.active = 0;
        rec.port_or_bus_id = 0;
        rec.cap = CapabilityToken::empty();
        let next_gen = if handle.generation() == u16::MAX {
            1
        } else {
            handle.generation() + 1
        };
        if next_gen > rec.next_gen || handle.generation() == u16::MAX {
            rec.next_gen = next_gen;
        }
    }

    let gen = LAST_HOTPLUG_GEN.fetch_add(1, Ordering::AcqRel).max(1);
    broadcast_hotplug_to_gui_and_apps(
        DeviceEvent::Removed {
            driver_id: handle.raw(),
        },
        info.token,
        gen,
        true,
    );
    true
}

pub fn drain_hotplug_and_persist_rings(bridge: &mut OsHotPlugBridge) -> u32 {
    let iters = bridge.max_iterations.max(1).min(4096);
    let mut processed = 0u32;
    let mut round = 0u32;

    while round < iters {
        let mut round_events = 0u32;

        if !bridge.hotplug_ring.is_null() {
            // SAFETY: Caller passes an initialized lock-free `SpscRing<HotPlugEvent, 64>`.
            let hp_ring = unsafe { &*bridge.hotplug_ring };
            while let Some(ev) = hp_ring.pop() {
                if process_hotplug_event(&ev, bridge) {
                    processed = processed.saturating_add(1);
                }
                round_events = round_events.saturating_add(1);
            }
        }

        if !bridge.persist_ring.is_null() {
            // SAFETY: Caller passes an initialized lock-free `SpscRing<IpcMessage, 32>`.
            let p_ring = unsafe { &*bridge.persist_ring };
            while let Some(msg) = p_ring.pop() {
                if msg.opcode == GUI_IPC_OP_POWER_EVENT {
                    let _ = handle_gui_power_ipc(&msg);
                } else if !bridge.profile_ptr.is_null() {
                    // SAFETY: Caller provides a valid sealed `SavedHardwareProfile`.
                    let prof = unsafe { &*bridge.profile_ptr };
                    let cache = if !bridge.cache_ptr.is_null() {
                        // SAFETY: Caller provides an initialized `NativeCacheHeader`.
                        Some(unsafe { *bridge.cache_ptr })
                    } else {
                        None
                    };
                    let bw = if bridge.block_write_addr != 0 {
                        // SAFETY: Verified OS->Driver block write-back callback.
                        Some(unsafe {
                            core::mem::transmute::<usize, abanto_abi::BlockWriteFn>(
                                bridge.block_write_addr as usize,
                            )
                        })
                    } else {
                        None
                    };
                    let _ = afs24::atomic_commit_system_files(
                        prof,
                        cache.as_ref(),
                        &msg.token,
                        bw,
                    );
                }
                processed = processed.saturating_add(1);
                round_events = round_events.saturating_add(1);
            }
        }

        if round_events == 0 && bridge.max_iterations <= 1 {
            break;
        }
        if round_events == 0 {
            core::hint::spin_loop();
        }
        round += 1;
    }

    bridge.events_processed = processed;
    processed
}

pub fn drain_bound_bridge_once() -> u32 {
    if !BRIDGE_BOUND.load(Ordering::Acquire) {
        return 0;
    }
    // SAFETY: Single OS coordinator polling bound `HOTPLUG_BRIDGE`.
    let bridge = unsafe { &mut *HOTPLUG_BRIDGE.0.get() };
    drain_hotplug_and_persist_rings(bridge)
}

pub fn sync_bound_bridge_if_needed(bridge: &OsHotPlugBridge) {
    if bridge.abi_version == ABANTO_ABI_VERSION
        && (bridge.struct_size as usize) >= core::mem::size_of::<OsHotPlugBridge>()
    {
        let _ = bind_hotplug_bridge(bridge);
    }
}

/// Executes user-space `SYS_DEV_IOCTL` for Unified Power Management (`PowerOff`, `Sleep`, `Restart`):
/// flushes AFS24 metadata journal, invokes `on_power_state_change` on all active dynamic `driver_id`s,
/// triggers unified platform ACPI/PSCI transition, and emits an ABI power state IPC event.
pub fn sys_dev_ioctl(req: &mut DevIoctlRequest) -> i32 {
    let abi_rc = req.validate_abi();
    if abi_rc != AbiStatus::Ok as i32 {
        req.result = abi_rc;
        return abi_rc;
    }
    if req.ioctl_cmd != DEV_IOCTL_POWER && req.ioctl_cmd != DEV_IOCTL_POWER_PREPARE {
        req.result = AbiStatus::UnsupportedOp as i32;
        return req.result;
    }
    let Some(action) = PowerAction::from_u32(req.action) else {
        req.result = AbiStatus::UnsupportedOp as i32;
        return req.result;
    };

    let target_state = action.target_state();
    req.target_state = target_state as u32;
    let _gen = afs24::flush_journal_for_power(req.action);

    // SAFETY: Reading bound bridge & driver list inside Ring-3 OS coordinator.
    let bridge = unsafe { *HOTPLUG_BRIDGE.0.get() };
    let drivers_copy = unsafe { (*PROCS.0.get()).drivers };

    let mut rc = AbiStatus::Ok as i32;
    if bridge.driver_entry_addr != 0 {
        let drv_fn: DriverAbiEntryFn =
            unsafe { core::mem::transmute(bridge.driver_entry_addr as usize) };

        let mut i = 0usize;
        while i < MAX_DRIVER_SLOTS {
            let rec = &drivers_copy[i];
            if rec.active != 0 && rec.driver_id != INVALID_DRIVER_ID {
                let mut hook_req = DriverAbiRequest::empty();
                hook_req.op = DriverAbiOp::OnPowerStateChange as u32;
                hook_req.bound_count = rec.driver_id;
                hook_req.lba = req.action as u64;
                hook_req.buf_len = (target_state as u32) as u64;
                hook_req.token = rec.cap;
                hook_req.profile_ptr = bridge.profile_ptr;
                hook_req.hid_ring = bridge.gui_event_ring;
                let _ = drv_fn(&mut hook_req);
            }
            i += 1;
        }

        // Also run a wildcard broadcast (`INVALID_DRIVER_ID`) so registered subsystems without slot records quiesce cleanly.
        let mut bcast_req = DriverAbiRequest::empty();
        bcast_req.op = DriverAbiOp::OnPowerStateChange as u32;
        bcast_req.bound_count = INVALID_DRIVER_ID;
        bcast_req.lba = req.action as u64;
        bcast_req.buf_len = (target_state as u32) as u64;
        bcast_req.token = req.token;
        bcast_req.profile_ptr = bridge.profile_ptr;
        bcast_req.hid_ring = bridge.gui_event_ring;
        let _ = drv_fn(&mut bcast_req);

        if req.ioctl_cmd == DEV_IOCTL_POWER {
            let mut pwr_req = DriverAbiRequest::empty();
            pwr_req.op = DriverAbiOp::PowerTransition as u32;
            pwr_req.bound_count = req.driver_id;
            pwr_req.lba = req.acpi_rsdp_or_dtb;
            pwr_req.buf_len = ((req.flags as u64) << 32) | (req.action as u64);
            pwr_req.token = req.token;
            pwr_req.profile_ptr = bridge.profile_ptr;
            pwr_req.hid_ring = bridge.gui_event_ring;
            let drv_rc = drv_fn(&mut pwr_req);
            if drv_rc < 0 {
                rc = drv_rc;
            } else if pwr_req.result < 0 {
                rc = pwr_req.result;
            }
        }
    }

    if BRIDGE_BOUND.load(Ordering::Acquire) && !bridge.gui_event_ring.is_null() {
        // SAFETY: Caller bound an initialized `SpscRing<IpcMessage, 64>` for GUI IPC events.
        let gui_ring = unsafe { &*bridge.gui_event_ring };
        let mut msg = IpcMessage::empty();
        msg.src_pid = 2;
        msg.dst_pid = 3;
        msg.opcode = ABI_OP_POWER_STATE;
        msg.arg0 = req.action as u64;
        msg.arg1 = ((target_state as u32 as u64) << 32) | (req.flags as u64);
        msg.token = req.token;
        let _ = gui_ring.push(msg);
    }

    LAST_POWER_ACTION.store(req.action, Ordering::Release);
    LAST_POWER_STATE.store(target_state as u32, Ordering::Release);
    req.result = rc;
    rc
}

pub fn handle_gui_power_ipc(msg: &IpcMessage) -> i32 {
    if msg.opcode != GUI_IPC_OP_POWER_EVENT && msg.opcode != ABI_OP_POWER_STATE {
        return AbiStatus::UnsupportedOp as i32;
    }
    let mut req = DevIoctlRequest::empty();
    req.ioctl_cmd = DEV_IOCTL_POWER;
    req.action = (msg.arg0 & 0xFFFF_FFFF) as u32;
    req.acpi_rsdp_or_dtb = msg.arg1;
    req.flags = msg.payload_crc;
    req.token = msg.token;
    sys_dev_ioctl(&mut req)
}
