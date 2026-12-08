//! ELF 启动随机数、时钟与活跃进程表。平台未提供种子或 RTC 时向调用者报告缺失。
use super::Task;
use crate::fs::{MountNamespace, ProcTaskStatus};
use alloc::{collections::BTreeMap, string::String, sync::Arc};
use core::sync::atomic::{AtomicU64, Ordering};
use rand_chacha::{
    ChaCha20Rng,
    rand_core::{RngCore, SeedableRng},
};
use spin::{Mutex, Once};

static ENTROPY: Mutex<Option<ChaCha20Rng>> = Mutex::new(None);
static WALL_CLOCK: Once<(u64, u64, u64)> = Once::new();
pub(super) const RUNNING: &str = "R (running)";
pub(super) const SLEEPING: &str = "S (sleeping)";
pub(super) const STOPPED: &str = "T (stopped)";

struct ProcSnapshot {
    status: ProcTaskStatus,
    locked_bytes: Option<Arc<AtomicU64>>,
    mount_ns: Option<Arc<MountNamespace>>,
}

impl ProcSnapshot {
    fn new(task: &Task, state: &'static str, threads: usize) -> Self {
        let creds = &task.creds;
        let name = task.comm.split(|&c| c == 0).next().unwrap_or_default();
        Self {
            status: ProcTaskStatus {
                name: String::from_utf8_lossy(name).into_owned(),
                state,
                tgid: task.tgid as u64,
                pid: task.pid as u64,
                ppid: task.parent as u64,
                uid: [creds.uid, creds.euid, creds.suid, creds.euid],
                gid: [creds.gid, creds.egid, creds.sgid, creds.egid],
                groups: creds.groups.clone(),
                vm_lck_kib: 0,
                threads,
            },
            locked_bytes: Some(task.memory.borrow().locked_bytes_counter()),
            mount_ns: Some(task.mount_ns.clone()),
        }
    }
}

static PROC_TASKS: Mutex<BTreeMap<u64, ProcSnapshot>> = Mutex::new(BTreeMap::new());
static CURRENT_PROC: Mutex<Option<(u64, Option<ProcSnapshot>)>> = Mutex::new(None);

/// 调度器在系统调用期间提供当前线程的视图。进程表平时保留组长（或仍存活的组员）。
pub(super) fn with_current_task<T>(task: &mut Task, run: impl FnOnce(&mut Task) -> T) -> T {
    struct Scope;
    impl Drop for Scope {
        fn drop(&mut self) {
            let current = CURRENT_PROC.lock().take();
            drop(current);
        }
    }

    let tgid = task.tgid as u64;
    let snapshot = PROC_TASKS.lock().get(&tgid).and_then(|entry| {
        (entry.status.pid != task.pid as u64)
            .then(|| ProcSnapshot::new(task, RUNNING, entry.status.threads))
    });
    *CURRENT_PROC.lock() = Some((tgid, snapshot));
    let _scope = Scope;
    run(task)
}

fn query<T>(pid: Option<u64>, read: impl FnOnce(&ProcSnapshot) -> T) -> Option<T> {
    let current = CURRENT_PROC.lock();
    let pid = pid.or_else(|| current.as_ref().map(|(tgid, _)| *tgid))?;
    if let Some((tgid, Some(snapshot))) = current.as_ref()
        && *tgid == pid
    {
        return Some(read(snapshot));
    }
    PROC_TASKS.lock().get(&pid).map(read)
}

pub fn current_mount_namespace(pid: Option<u64>) -> Option<Arc<MountNamespace>> {
    query(pid, |entry| entry.mount_ns.clone()).flatten()
}

pub fn task_status(pid: Option<u64>) -> Option<ProcTaskStatus> {
    query(pid, |entry| {
        let mut status = entry.status.clone();
        status.vm_lck_kib = entry
            .locked_bytes
            .as_ref()
            .map_or(0, |c| c.load(Ordering::Relaxed) / 1024);
        status
    })
}

pub(super) fn register_task(task: &Task) {
    let old = PROC_TASKS
        .lock()
        .insert(task.tgid as u64, ProcSnapshot::new(task, RUNNING, 1));
    drop(old);
}

pub(super) fn refresh_task(task: &Task) {
    let old = {
        let mut tasks = PROC_TASKS.lock();
        let Some(entry) = tasks.get_mut(&(task.tgid as u64)) else {
            return;
        };
        if entry.status.pid != task.pid as u64 {
            return;
        }
        let snapshot = ProcSnapshot::new(task, entry.status.state, entry.status.threads);
        core::mem::replace(entry, snapshot)
    };
    drop(old);
}

pub(super) fn set_task_state(task: &Task, state: &'static str) {
    if let Some(entry) = PROC_TASKS.lock().get_mut(&(task.tgid as u64))
        && entry.status.pid == task.pid as u64
    {
        entry.status.state = state;
    }
}

pub(super) fn add_thread(tgid: usize) {
    if let Some(entry) = PROC_TASKS.lock().get_mut(&(tgid as u64)) {
        entry.status.threads += 1;
    }
}

pub(super) fn remove_thread(exiting: &Task, survivor: &Task, state: &'static str) {
    let old = {
        let mut tasks = PROC_TASKS.lock();
        let Some(entry) = tasks.get_mut(&(exiting.tgid as u64)) else {
            return;
        };
        entry.status.threads -= 1;
        if entry.status.pid != exiting.pid as u64 {
            return;
        }
        let snapshot = ProcSnapshot::new(survivor, state, entry.status.threads);
        core::mem::replace(entry, snapshot)
    };
    drop(old);
}

pub(super) fn reparent(tgid: usize, ppid: usize) {
    if let Some(entry) = PROC_TASKS.lock().get_mut(&(tgid as u64)) {
        entry.status.ppid = ppid as u64;
    }
}

pub(super) fn mark_zombie(tgid: usize) {
    let ns = {
        let mut tasks = PROC_TASKS.lock();
        let Some(entry) = tasks.get_mut(&(tgid as u64)) else {
            return;
        };
        entry.status.pid = tgid as u64;
        entry.status.state = "Z (zombie)";
        entry.status.threads = 1;
        entry.locked_bytes.take();
        entry.mount_ns.take()
    };
    drop(ns);
}

pub(super) fn unregister_tgid(tgid: usize) {
    let old = PROC_TASKS.lock().remove(&(tgid as u64));
    drop(old);
}

pub(super) fn clear_tgids() {
    let map = core::mem::take(&mut *PROC_TASKS.lock());
    drop(map);
}

pub fn tgid_exists(tgid: usize) -> bool {
    PROC_TASKS.lock().contains_key(&(tgid as u64))
}

pub fn init(seed: Option<[u8; 32]>, realtime: Option<(u64, u64)>, frequency: u64) {
    *ENTROPY.lock() = seed.map(ChaCha20Rng::from_seed);
    if let Some((epoch, ticks)) = realtime {
        WALL_CLOCK.call_once(|| (epoch, ticks, frequency));
    }
}

pub fn random(dst: &mut [u8]) -> bool {
    if let Some(rng) = ENTROPY.lock().as_mut() {
        rng.fill_bytes(dst);
        true
    } else {
        false
    }
}

/// 供 `/dev/urandom` 与 `/dev/random` 使用：优先用 DTB 熵池，缺失时以时钟种子兜底。
pub fn fill_urandom(dst: &mut [u8]) {
    if !random(dst) {
        let mut rng = ChaCha20Rng::seed_from_u64(crate::hal::read_time());
        rng.fill_bytes(dst);
    }
}

/// 无 DTB 种子时仍提供 libc 要求的 16 字节 AT_RANDOM。时钟只作启动兜底，
/// 不初始化熵池，应用请求 getrandom 时仍会收到永久不可用的错误。
pub fn startup_bytes() -> [u8; 16] {
    let mut bytes = [0u8; 16];
    if !random(&mut bytes) {
        let mut rng = ChaCha20Rng::seed_from_u64(crate::hal::read_time());
        rng.fill_bytes(&mut bytes);
    }
    bytes
}

pub fn realtime_ns() -> Option<u64> {
    let &(epoch, start, freq) = WALL_CLOCK.get()?;
    let elapsed = u128::from(crate::hal::read_time().saturating_sub(start)) * 1_000_000_000
        / u128::from(freq);
    epoch.checked_add(u64::try_from(elapsed).ok()?)
}
