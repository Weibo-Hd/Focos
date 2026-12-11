//! ELF 启动随机数、时钟与活跃进程表。平台未提供种子或 RTC 时向调用者报告缺失。
use super::{Scheduler, Task};
use crate::fs::{FsError, MountNamespace, ProcTaskStatus};
use alloc::{collections::BTreeMap, string::String, sync::Arc, vec::Vec};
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
static CLOCK_FREQ: AtomicU64 = AtomicU64::new(10_000_000);

struct ProcSnapshot {
    status: ProcTaskStatus,
    dumpable: u8,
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
            dumpable: task.dumpable,
            locked_bytes: Some(task.memory.borrow().locked_bytes_counter()),
            mount_ns: Some(task.mount_ns.clone()),
        }
    }
}

static PROC_TASKS: Mutex<BTreeMap<u64, ProcSnapshot>> = Mutex::new(BTreeMap::new());
static CURRENT_PROC: Mutex<Option<(u64, Option<ProcSnapshot>)>> = Mutex::new(None);

#[derive(Clone, Copy)]
struct ProcView {
    scheduler: *const Scheduler,
    caller: *const Task,
}

// SAFETY: 单核内核同步系统调用路径下，仅在 `with_proc_view` 作用域内持有只读共享引用指针，
// 期间 `Scheduler` 与 `Task` 均以 `&` 不可变借用，无跨核并发访问与可变别名。
unsafe impl Send for ProcView {}

static ACTIVE_PROC_VIEW: Mutex<Option<ProcView>> = Mutex::new(None);

/// 在系统调用执行 VFS 操作期间暴露只读进程表视图，供 `ProcFs` 实时读取 `maps`/`fd` 并复用 `check_proc_ptrace_read`。
pub(super) fn with_proc_view<R>(scheduler: &Scheduler, caller: &Task, f: impl FnOnce() -> R) -> R {
    struct Guard(Option<ProcView>);
    impl Drop for Guard {
        fn drop(&mut self) {
            *ACTIVE_PROC_VIEW.lock() = self.0;
        }
    }
    let prev = ACTIVE_PROC_VIEW.lock().replace(ProcView {
        scheduler: core::ptr::from_ref(scheduler),
        caller: core::ptr::from_ref(caller),
    });
    let _guard = Guard(prev);
    f()
}

fn with_active_proc_view<R>(f: impl FnOnce(&Scheduler, &Task) -> R) -> Option<R> {
    let view = *ACTIVE_PROC_VIEW.lock();
    let view = view?;
    // SAFETY: 指针由外层 `with_proc_view(&Scheduler, &Task, ...)` 保证在整个闭包生命周期内有效且无可变借用。
    let (scheduler, caller) = unsafe { (&*view.scheduler, &*view.caller) };
    Some(f(scheduler, caller))
}

fn map_ptrace_err(errno: isize) -> FsError {
    match errno {
        super::error::EACCES | super::error::EPERM => FsError::PermissionDenied,
        _ => FsError::NotFound,
    }
}

fn zombie_ptrace_check(caller: &Task, target_tgid: usize) -> Option<Result<(), FsError>> {
    let tasks = PROC_TASKS.lock();
    let snap = tasks.get(&(target_tgid as u64))?;
    let st = &snap.status;
    let allowed = caller.creds.euid == 0
        || caller.tgid as u64 == st.tgid
        || (snap.dumpable == 1
            && [st.uid[0], st.uid[1], st.uid[2]] == [caller.creds.euid; 3]
            && [st.gid[0], st.gid[1], st.gid[2]] == [caller.creds.egid; 3]);
    Some(if allowed {
        Ok(())
    } else {
        Err(FsError::PermissionDenied)
    })
}

fn find_live_target<'a>(
    scheduler: &'a Scheduler,
    caller: &'a Task,
    target_tgid: usize,
) -> Option<&'a Task> {
    if target_tgid == caller.tgid {
        if caller.pid == target_tgid {
            return Some(caller);
        }
        return Some(scheduler.live_task_by_tgid(target_tgid).unwrap_or(caller));
    }
    scheduler.live_task_by_tgid(target_tgid)
}

pub fn pid_maps(pid: Option<u64>) -> Result<String, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        if find_live_target(scheduler, caller, target_tgid).is_some() {
            let target = scheduler
                .check_proc_ptrace_read(caller, target_tgid)
                .map_err(map_ptrace_err)?;
            return Ok(target.memory.borrow().format_maps());
        }
        if let Some(res) = zombie_ptrace_check(caller, target_tgid) {
            res?;
            return Ok(String::new());
        }
        Err(FsError::NotFound)
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_fds(pid: Option<u64>) -> Result<Vec<usize>, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        if find_live_target(scheduler, caller, target_tgid).is_some() {
            let target = scheduler
                .check_proc_ptrace_read(caller, target_tgid)
                .map_err(map_ptrace_err)?;
            return Ok(target.fds.open_fd_numbers());
        }
        if let Some(res) = zombie_ptrace_check(caller, target_tgid) {
            res?;
            return Ok(Vec::new());
        }
        Err(FsError::NotFound)
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_fd_mode(pid: Option<u64>, fd: usize) -> Option<u16> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).ok()?,
        };
        let target = find_live_target(scheduler, caller, target_tgid)?;
        let file = target.fds.get(fd).ok()?;
        let (r, w) = file.proc_access_caps();
        Some(0o120100 | if r { 0o400 } else { 0 } | if w { 0o200 } else { 0 })
    })
    .flatten()
}

pub fn pid_fd_target(pid: Option<u64>, fd: usize) -> Result<String, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        let target = scheduler
            .check_proc_ptrace_read(caller, target_tgid)
            .map_err(map_ptrace_err)?;
        target.fds.proc_fd_target(fd).ok_or(FsError::NotFound)
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_fd_magic_target(
    pid: Option<u64>,
    fd: usize,
) -> Result<Option<crate::fs::MagicLinkTarget>, FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        let target = scheduler
            .check_proc_ptrace_read(caller, target_tgid)
            .map_err(map_ptrace_err)?;
        match target.fds.proc_fd_vfs_node(fd) {
            Some(Ok(desc)) => Ok(Some(crate::fs::MagicLinkTarget::VfsNode(desc))),
            Some(Err(())) => Ok(Some(crate::fs::MagicLinkTarget::NonVfsFd(pid, fd))),
            None => Err(FsError::NotFound),
        }
    })
    .unwrap_or(Ok(None))
}

pub fn current_tgid() -> Option<u64> {
    with_active_proc_view(|_, caller| caller.tgid as u64)
        .or_else(|| task_status(None).map(|st| st.tgid))
}

pub fn check_pid_ptrace_read(pid: Option<u64>) -> Result<(), FsError> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| FsError::NotFound)?,
        };
        if find_live_target(scheduler, caller, target_tgid).is_some() {
            return scheduler
                .check_proc_ptrace_read(caller, target_tgid)
                .map(|_| ())
                .map_err(map_ptrace_err);
        }
        zombie_ptrace_check(caller, target_tgid).unwrap_or(Err(FsError::NotFound))
    })
    .unwrap_or(Err(FsError::NotFound))
}

pub fn pid_fd_owner(pid: Option<u64>) -> Option<(u32, u32)> {
    with_active_proc_view(|scheduler, caller| {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).ok()?,
        };
        if target_tgid == caller.tgid {
            return Some((caller.creds.euid, caller.creds.egid));
        }
        if let Some(target) = scheduler.live_task_by_tgid(target_tgid) {
            return if target.dumpable == 1 {
                Some((target.creds.euid, target.creds.egid))
            } else {
                Some((0, 0))
            };
        }
        let tasks = PROC_TASKS.lock();
        let snap = tasks.get(&(target_tgid as u64))?;
        if snap.dumpable == 1 {
            Some((snap.status.uid[1], snap.status.gid[1]))
        } else {
            Some((0, 0))
        }
    })
    .flatten()
}

pub fn shm_limits() -> (usize, usize, u64) {
    (
        super::shm::MAX_SHM_BYTES,
        super::shm::SHMALL,
        super::shm::SHMMNI,
    )
}

pub fn pipe_max_size() -> usize {
    super::fd::PIPE_MAX_SZ
}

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
    CLOCK_FREQ.store(frequency.max(1), Ordering::Relaxed);
    *ENTROPY.lock() = seed.map(ChaCha20Rng::from_seed);
    if let Some((epoch, ticks)) = realtime {
        WALL_CLOCK.call_once(|| (epoch, ticks, frequency));
    }
}

pub fn timer_freq() -> u64 {
    CLOCK_FREQ.load(Ordering::Relaxed).max(1)
}

pub fn monotonic_ns() -> u64 {
    let freq = timer_freq();
    let ns = u128::from(crate::hal::read_time()) * 1_000_000_000 / u128::from(freq);
    u64::try_from(ns).unwrap_or(u64::MAX)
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
