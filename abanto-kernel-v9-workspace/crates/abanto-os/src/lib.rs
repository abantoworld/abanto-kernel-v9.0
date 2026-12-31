#![no_std]
#![no_main]
#![deny(unsafe_op_in_unsafe_fn)]

//! ABANTO OS v9.0 (abanto-os.aos) — Independent Core 02.
//! Ring-3 OS services: ABANTO-AFS24 journaled extent filesystem (with real block
//! write-back across driver capability), zero-heap Network Stack, and SMP Process Manager.

pub mod afs24;
pub mod net;
pub mod proc_mgr;

use abanto_abi::{
    AbiStatus, BlockWriteFn, CapabilityToken, OsAbiOp, OsAbiRequest, SavedHardwareProfile,
    VfsDirSnapshot,
};
use core::panic::PanicInfo;

#[no_mangle]
#[link_section = ".text.entry"]
pub extern "C" fn abanto_os_abi_entry(req_ptr: *mut OsAbiRequest) -> i32 {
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
        let driver_id = req.afs24_generation;
        let attached = ((req.active_procs >> 8) & 0xFF) as u8;
        let class_code = (req.active_procs & 0xFF) as u8;
        let rc = if attached != 0 {
            proc_mgr::register_hotplug_driver(driver_id, class_code, req.storage_cap)
        } else {
            proc_mgr::detach_hotplug_driver(driver_id)
        };
        req.active_procs = proc_mgr::active_driver_count();
        req.result = rc;
        return rc;
    }
    req.result = AbiStatus::UnsupportedOp as i32;
    AbiStatus::UnsupportedOp as i32
}

#[no_mangle]
pub extern "C" fn abanto_os_service_init() {
    proc_mgr::init_with_cores(1);
    net::init();
}

#[no_mangle]
pub extern "C" fn abanto_os_persist_profile(profile: *const SavedHardwareProfile) -> i32 {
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

#[cfg(not(test))]
#[panic_handler]
fn os_panic(_info: &PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
