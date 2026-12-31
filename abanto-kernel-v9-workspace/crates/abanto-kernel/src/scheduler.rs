//! Fixed-Capacity Preemptive Priority Round-Robin Scheduler (zero heap).

use core::cell::UnsafeCell;

pub const MAX_TASKS: usize = 32;

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Free = 0,
    Ready = 1,
    Running = 2,
    Blocked = 3,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TaskSlot {
    pub pid: u16,
    pub priority: u8,
    pub state: TaskState,
    pub quantum_remaining: u16,
    pub ring_level: u8,
    pub _pad: u8,
}

impl TaskSlot {
    const fn empty() -> Self {
        Self {
            pid: 0,
            priority: 0,
            state: TaskState::Free,
            quantum_remaining: 0,
            ring_level: 3,
            _pad: 0,
        }
    }
}

struct SchedulerState {
    current_idx: usize,
    tasks: [TaskSlot; MAX_TASKS],
}

struct SyncSched(UnsafeCell<SchedulerState>);

// SAFETY: Accessed strictly from Ring-0 scheduling context.
unsafe impl Sync for SyncSched {}

static SCHED: SyncSched = SyncSched(UnsafeCell::new(SchedulerState {
    current_idx: 0,
    tasks: [TaskSlot::empty(); MAX_TASKS],
}));

pub fn init_scheduler() {
    // SAFETY: Single-core init.
    unsafe {
        let s = &mut *SCHED.0.get();
        s.current_idx = 0;
        s.tasks = [TaskSlot::empty(); MAX_TASKS];
    }
}

pub fn spawn_core_service(pid: u16, priority: u8) -> bool {
    // SAFETY: Ring-0 task insertion.
    let s = unsafe { &mut *SCHED.0.get() };
    let mut i = 0;
    while i < MAX_TASKS {
        if s.tasks[i].state == TaskState::Free {
            s.tasks[i] = TaskSlot {
                pid,
                priority,
                state: TaskState::Ready,
                quantum_remaining: 16,
                ring_level: 3,
                _pad: 0,
            };
            return true;
        }
        i += 1;
    }
    false
}

pub fn schedule_next() -> u16 {
    // SAFETY: Ring-0 scheduling pick.
    let s = unsafe { &mut *SCHED.0.get() };
    let mut best_idx: Option<usize> = None;
    let mut best_prio: u8 = u8::MAX;
    let start = (s.current_idx + 1) % MAX_TASKS;
    let mut step = 0;
    while step < MAX_TASKS {
        let idx = (start + step) % MAX_TASKS;
        let t = s.tasks[idx];
        if (t.state == TaskState::Ready || t.state == TaskState::Running) && t.priority < best_prio {
            best_prio = t.priority;
            best_idx = Some(idx);
        }
        step += 1;
    }
    if let Some(idx) = best_idx {
        s.tasks[s.current_idx].state = TaskState::Ready;
        s.tasks[idx].state = TaskState::Running;
        s.current_idx = idx;
        s.tasks[idx].pid
    } else {
        0
    }
}
