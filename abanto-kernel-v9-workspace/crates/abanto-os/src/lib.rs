#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ABANTO OS v9.0 (abanto-os.aos) — Independent Core 02.
//! Ring-3 OS services: ABANTO-AFS24 journaled extent filesystem (with real block
//! write-back across driver capability), zero-heap Network Stack, SMP Process Manager,
//! and active hot-plug / `DriverSlotTable` runtime coordinator.

pub mod afs24;
pub mod net;
pub mod proc_mgr;

use abanto_abi::{
    AbiStatus, ApmControlRequest, ApmOp, BlockWriteFn, CapabilityToken, DevIoctlRequest,
    DeviceEvent, OsAbiOp, OsAbiRequest, OsAppEndpointDesc, OsHotPlugBridge, SavedHardwareProfile,
    VfsDirSnapshot, DEV_IOCTL_POWER,
};
use core::panic::PanicInfo;

fn abanto_os_bind_hotplug_bridge_impl(bridge_ptr: *const OsHotPlugBridge) -> i32 {
    if bridge_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `OsHotPlugBridge` across C/SysV ABI.
    proc_mgr::bind_hotplug_bridge(unsafe { &*bridge_ptr })
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_os_bind_hotplug_bridge(bridge_ptr: *const OsHotPlugBridge) -> i32 {
    abanto_os_bind_hotplug_bridge_impl(bridge_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_os_bind_hotplug_bridge(bridge_ptr: *const OsHotPlugBridge) -> i32 {
    abanto_os_bind_hotplug_bridge_impl(bridge_ptr)
}

fn abanto_os_register_app_endpoint_impl(desc_ptr: *const OsAppEndpointDesc) -> i32 {
    if desc_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `OsAppEndpointDesc` across C/SysV ABI.
    proc_mgr::register_app_endpoint(unsafe { &*desc_ptr })
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_os_register_app_endpoint(desc_ptr: *const OsAppEndpointDesc) -> i32 {
    abanto_os_register_app_endpoint_impl(desc_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_os_register_app_endpoint(desc_ptr: *const OsAppEndpointDesc) -> i32 {
    abanto_os_register_app_endpoint_impl(desc_ptr)
}

fn abanto_os_hotplug_poll_once_impl(bridge_ptr: *mut OsHotPlugBridge) -> i32 {
    if bridge_ptr.is_null() {
        return proc_mgr::drain_bound_bridge_once() as i32;
    }
    // SAFETY: Caller supplies a valid mutable `OsHotPlugBridge` across C/SysV ABI.
    let bridge = unsafe { &mut *bridge_ptr };
    let rc = bridge.validate_abi();
    if rc != AbiStatus::Ok as i32 {
        return rc;
    }
    proc_mgr::sync_bound_bridge_if_needed(bridge);
    bridge.max_iterations = 1;
    proc_mgr::drain_hotplug_and_persist_rings(bridge) as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_os_hotplug_poll_once(bridge_ptr: *mut OsHotPlugBridge) -> i32 {
    abanto_os_hotplug_poll_once_impl(bridge_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_os_hotplug_poll_once(bridge_ptr: *mut OsHotPlugBridge) -> i32 {
    abanto_os_hotplug_poll_once_impl(bridge_ptr)
}

fn abanto_os_sys_dev_ioctl_impl(req_ptr: *mut DevIoctlRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller passes a valid mutable `DevIoctlRequest` across C/SysV ABI.
    proc_mgr::sys_dev_ioctl(unsafe { &mut *req_ptr })
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_os_sys_dev_ioctl(req_ptr: *mut DevIoctlRequest) -> i32 {
    abanto_os_sys_dev_ioctl_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_os_sys_dev_ioctl(req_ptr: *mut DevIoctlRequest) -> i32 {
    abanto_os_sys_dev_ioctl_impl(req_ptr)
}

fn abanto_os_hotplug_service_loop_impl(
    bridge_ptr: *mut OsHotPlugBridge,
    max_iters: u32,
) -> i32 {
    if bridge_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid mutable `OsHotPlugBridge` across C/SysV ABI.
    let bridge = unsafe { &mut *bridge_ptr };
    let rc = bridge.validate_abi();
    if rc != AbiStatus::Ok as i32 {
        return rc;
    }
    proc_mgr::sync_bound_bridge_if_needed(bridge);
    bridge.max_iterations = max_iters.max(1);
    proc_mgr::drain_hotplug_and_persist_rings(bridge) as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_os_hotplug_service_loop(
    bridge_ptr: *mut OsHotPlugBridge,
    max_iters: u32,
) -> i32 {
    abanto_os_hotplug_service_loop_impl(bridge_ptr, max_iters)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_os_hotplug_service_loop(
    bridge_ptr: *mut OsHotPlugBridge,
    max_iters: u32,
) -> i32 {
    abanto_os_hotplug_service_loop_impl(bridge_ptr, max_iters)
}

fn abanto_os_abi_entry_impl(req_ptr: *mut OsAbiRequest) -> i32 {
    if req_ptr.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid `OsAbiRequest` buffer across the C ABI boundary.
    let req = unsafe { &mut *req_ptr };
    let abi_rc = req.validate_abi();
    if abi_rc != AbiStatus::Ok as i32 {
        req.result = abi_rc;
        return abi_rc;
    }
    if req.op == OsAbiOp::InitSmp as u32 {
        proc_mgr::init_with_cores(req.smp_cpu_count.max(1));
        net::init();
        req.active_procs = proc_mgr::active_count();
        req.result = 0;
        return 0;
    }
    if req.op == OsAbiOp::Afs24Persist as u32 {
        if req._reserved == 1 {
            let br: Option<afs24::BlockReadFn> = if req.block_write_addr != 0 {
                // SAFETY: Caller passes the verified OS->Driver block read trampoline.
                Some(unsafe { core::mem::transmute::<usize, afs24::BlockReadFn>(req.block_write_addr as usize) })
            } else {
                None
            };
            let ok = afs24::cold_boot_load_system_files(&req.storage_cap, br);
            req.afs24_generation = afs24::current_generation();
            req.result = if ok { 0 } else { -6 };
            return req.result;
        }
        if req.profile_ptr.is_null() {
            req.result = -3;
            return -3;
        }
        // SAFETY: Caller supplies a valid sealed `SavedHardwareProfile`.
        let prof = unsafe { *req.profile_ptr };
        let cache = if !req.cache_ptr.is_null() {
            // SAFETY: Caller supplies an initialized `NativeCacheHeader`.
            Some(unsafe { *req.cache_ptr })
        } else {
            None
        };
        let bw: Option<BlockWriteFn> = if req.block_write_addr != 0 {
            // SAFETY: Caller passes the verified OS->Driver block write-back trampoline.
            Some(unsafe { core::mem::transmute::<usize, BlockWriteFn>(req.block_write_addr as usize) })
        } else {
            None
        };
        let gen = afs24::atomic_commit_system_files(&prof, cache.as_ref(), &req.storage_cap, bw);
        req.afs24_generation = gen;
        req.result = if gen > 0 { 0 } else { -4 };
        return req.result;
    }
    if req.op == OsAbiOp::SpawnAep as u32 {
        let cores = req.smp_cpu_count.max(1);
        let core_cap = |slot: u32, perms: u32| CapabilityToken {
            slot_id: slot,
            generation: req.afs24_generation.max(1),
            perms,
            node_index: 0,
            class: 0,
            active: 1,
            mmio_base: 0,
            mmio_size: 0,
            irq_vector: 0,
            nonce: 0xA059_0000 ^ slot,
        };
        let _ = proc_mgr::register_process_on_core(1, 1, 0 % cores, core_cap(10, 0x3FF));
        let _ = proc_mgr::register_process_on_core(2, 2, 1 % cores, core_cap(11, 0x1FF));
        let _ = proc_mgr::register_process_on_core(3, 2, 2 % cores, core_cap(12, 0x0FF));
        let _ = proc_mgr::register_process_on_core(4, 3, 3 % cores, core_cap(13, 0x130));
        let _ = proc_mgr::register_process_on_core(5, 3, 0 % cores, core_cap(14, 0x150));
        let _ = proc_mgr::register_process_on_core(6, 3, 1 % cores, core_cap(15, 0x1C0));
        req.active_procs = proc_mgr::active_count();
        req.afs24_generation = afs24::current_generation();
        req.result = 0;
        return 0;
    }
    if req.op == OsAbiOp::ListVfs as u32 {
        if req.block_write_addr == 0 {
            req.result = -5;
            return -5;
        }
        // SAFETY: Caller passes a valid mutable `VfsDirSnapshot` pointer in `block_write_addr`.
        let snap = unsafe { &mut *(req.block_write_addr as usize as *mut VfsDirSnapshot) };
        afs24::populate_vfs_snapshot(snap);
        req.afs24_generation = snap.generation;
        req.result = 0;
        return 0;
    }
    if req.op == OsAbiOp::HotPlugNotify as u32 {
        if req.active_procs == u32::MAX && req.block_write_addr != 0 {
            let rc = abanto_os_register_app_endpoint_impl(req.block_write_addr as usize as *const OsAppEndpointDesc);
            req.result = rc;
            return rc;
        }
        let driver_id = req.afs24_generation;
        let attached = ((req.active_procs >> 8) & 0xFF) as u8;
        let class_code = (req.active_procs & 0xFF) as u8;
        let rc = if attached != 0 {
            proc_mgr::register_hotplug_driver(driver_id, class_code, req.storage_cap)
        } else {
            proc_mgr::detach_hotplug_driver(driver_id)
        };
        if rc == AbiStatus::Ok as i32 {
            let ev = if attached != 0 {
                DeviceEvent::Added { driver_id, class_code }
            } else {
                DeviceEvent::Removed { driver_id }
            };
            proc_mgr::broadcast_hotplug_to_gui_and_apps(
                ev,
                req.storage_cap,
                driver_id,
                req.block_write_addr != 0,
            );
        }
        req.active_procs = proc_mgr::active_driver_count();
        req.result = rc;
        return rc;
    }
    if req.op == OsAbiOp::PollHotPlug as u32 {
        if req.block_write_addr != 0 {
            let bridge_ptr = req.block_write_addr as usize as *mut OsHotPlugBridge;
            // SAFETY: Caller passes valid `OsHotPlugBridge` pointer in `block_write_addr`.
            let bridge = unsafe { &mut *bridge_ptr };
            let iters = bridge.max_iterations.max(req.afs24_generation).max(1);
            let rc = if iters > 1 {
                abanto_os_hotplug_service_loop_impl(bridge_ptr, iters)
            } else {
                abanto_os_hotplug_poll_once_impl(bridge_ptr)
            };
            if rc < 0 {
                req.result = rc;
                return rc;
            }
            req.afs24_generation = rc as u32;
        } else {
            let rc = abanto_os_hotplug_poll_once_impl(core::ptr::null_mut());
            req.afs24_generation = rc.max(0) as u32;
        }
        req.active_procs = proc_mgr::active_driver_count();
        req.result = AbiStatus::Ok as i32;
        return AbiStatus::Ok as i32;
    }
    if req.op == OsAbiOp::DevIoctl as u32 {
        if req.block_write_addr == 0 {
            req.result = AbiStatus::NullPointer as i32;
            return req.result;
        }
        let ioctl_ptr = req.block_write_addr as usize as *mut DevIoctlRequest;
        let rc = abanto_os_sys_dev_ioctl_impl(ioctl_ptr);
        // SAFETY: Validated non-null `DevIoctlRequest` pointer supplied in `block_write_addr`.
        let ioctl = unsafe { &*ioctl_ptr };
        req.afs24_generation = ioctl.target_state;
        req.result = rc;
        return rc;
    }
    if req.op == OsAbiOp::PowerControl as u32 {
        let mut ioctl = DevIoctlRequest::empty();
        ioctl.ioctl_cmd = DEV_IOCTL_POWER;
        ioctl.action = req.afs24_generation;
        ioctl.flags = req.active_procs;
        ioctl.acpi_rsdp_or_dtb = req.block_write_addr;
        ioctl.token = req.storage_cap;
        let rc = proc_mgr::sys_dev_ioctl(&mut ioctl);
        req.afs24_generation = ioctl.target_state;
        req.result = rc;
        return rc;
    }
    if req.op == OsAbiOp::ApmControl as u32 {
        if req.block_write_addr == 0 {
            req.result = AbiStatus::NullPointer as i32;
            return req.result;
        }
        // SAFETY: Caller supplies a valid mutable `ApmControlRequest` pointer in `block_write_addr`.
        let apm = unsafe { &mut *(req.block_write_addr as usize as *mut ApmControlRequest) };
        let bw: Option<BlockWriteFn> = if req._reserved != 0 {
            // SAFETY: Optional OS->Driver block write-back trampoline passed in `_reserved`.
            Some(unsafe { core::mem::transmute::<usize, BlockWriteFn>(req._reserved as usize) })
        } else {
            None
        };
        let nlen = (apm.name_len as usize).min(24);
        let name = &apm.name[..nlen];
        let ok = if apm.op == ApmOp::Install as u32 {
            afs24::apm_install(
                name,
                apm.flags,
                apm.size_bytes,
                apm.required_caps,
                apm.crc32,
                apm.class_code,
                &req.storage_cap,
                bw,
            )
        } else if apm.op == ApmOp::Remove as u32 {
            afs24::apm_remove(name, &req.storage_cap, bw)
        } else if apm.op == ApmOp::List as u32 {
            apm.result_count = afs24::apm_list(&mut apm.packages);
            true
        } else if apm.op == ApmOp::Info as u32 {
            if let Some(info) = afs24::apm_info(name) {
                apm.packages[0] = info;
                apm.result_count = 1;
                true
            } else {
                apm.result_count = 0;
                false
            }
        } else if apm.op == ApmOp::ShortcutSet as u32 {
            afs24::shortcut_set(name, apm.class_code, 0, 0, apm.flags, &req.storage_cap, bw)
        } else if apm.op == ApmOp::ShortcutRemove as u32 {
            afs24::shortcut_remove(name, &req.storage_cap, bw)
        } else if apm.op == ApmOp::ShortcutList as u32 {
            apm.result_count = afs24::shortcut_list(&mut apm.shortcuts);
            true
        } else {
            req.result = AbiStatus::UnsupportedOp as i32;
            return req.result;
        };
        req.afs24_generation = afs24::current_generation();
        req.active_procs = apm.result_count as u32;
        req.result = if ok { AbiStatus::Ok as i32 } else { -7 };
        return req.result;
    }
    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "sysv64" fn abanto_os_abi_entry(req_ptr: *mut OsAbiRequest) -> i32 {
    abanto_os_abi_entry_impl(req_ptr)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_os_abi_entry(req_ptr: *mut OsAbiRequest) -> i32 {
    abanto_os_abi_entry_impl(req_ptr)
}

fn abanto_os_service_init_impl() {
    proc_mgr::init_with_cores(1);
    net::init();
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_os_service_init() {
    abanto_os_service_init_impl();
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_os_service_init() {
    abanto_os_service_init_impl();
}

fn abanto_os_persist_profile_impl(profile: *const SavedHardwareProfile) -> i32 {
    if profile.is_null() {
        return AbiStatus::NullPointer as i32;
    }
    // SAFETY: Caller supplies a valid sealed `SavedHardwareProfile`.
    let snap = unsafe { *profile };
    if snap.verify_abi(core::mem::size_of::<SavedHardwareProfile>()) != AbiStatus::Ok as i32 {
        return AbiStatus::ProfileInvalid as i32;
    }
    if afs24::atomic_save_profile(&snap) {
        AbiStatus::Ok as i32
    } else {
        AbiStatus::AbiVersionMismatch as i32
    }
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "sysv64" fn abanto_os_persist_profile(profile: *const SavedHardwareProfile) -> i32 {
    abanto_os_persist_profile_impl(profile)
}
#[cfg(not(target_arch = "x86_64"))]
#[no_mangle]
pub extern "C" fn abanto_os_persist_profile(profile: *const SavedHardwareProfile) -> i32 {
    abanto_os_persist_profile_impl(profile)
}

#[cfg(not(test))]
#[panic_handler]
fn os_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
