//! 单 hart 用户进程：就绪队列、阻塞唤醒、退出回收及 Linux 系统调用。
mod abi;
mod elf;
mod error;
mod fd;
mod filemap;
mod files;
mod futex;
mod memory;
mod poll;
mod rt_prio;
pub mod runtime;
mod shm;
mod signal;
mod syscall;
mod sysv_ipc;

use crate::{
    fs::{
        FsCreds, FsError, MAY_READ, Metadata, MountNamespace, NodeKind, OpenFileDescription,
        OpenFlags, PathBase, Vfs,
    },
    hal::{self, Timer, UserContext, UserEvent, UserSignalAction},
    mm,
    sched::{RunQueue, SCHED_DEADLINE, SCHED_FIFO, SCHED_NORMAL, SchedEntity, SchedRank},
};
use alloc::{
    collections::BTreeMap,
    format,
    rc::Rc,
    string::{String, ToString},
    sync::Arc,
    vec,
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use error::*;
use fd::Fds;
use files::BootVolume;
use files::ProcessFiles;
use memory::Memory;

pub fn check_user_memory() {
    memory::check_user_memory().expect("user memory self-check");
}

#[derive(Clone, Copy, Default)]
struct Usage {
    user: u64,
    system: u64,
    peak_kib: u64,
    minor_faults: u64,
    input_blocks: u64,
    output_blocks: u64,
    voluntary: u64,
    involuntary: u64,
}

impl Usage {
    fn accumulate(&mut self, other: Self) {
        self.user = self.user.saturating_add(other.user);
        self.system = self.system.saturating_add(other.system);
        self.peak_kib = self.peak_kib.max(other.peak_kib);
        self.minor_faults = self.minor_faults.saturating_add(other.minor_faults);
        self.input_blocks = self.input_blocks.saturating_add(other.input_blocks);
        self.output_blocks = self.output_blocks.saturating_add(other.output_blocks);
        self.voluntary = self.voluntary.saturating_add(other.voluntary);
        self.involuntary = self.involuntary.saturating_add(other.involuntary);
    }

    /// Linux RV64 struct rusage。单 hart 按实际调度与后端块读写记账。
    fn write(&self, memory: &Memory, address: usize, frequency: u64) -> Result<()> {
        let mut words = [0u64; 18];
        for (i, ticks) in [(0, self.user), (2, self.system)] {
            words[i] = ticks / frequency;
            words[i + 1] =
                (u128::from(ticks % frequency) * 1_000_000 / u128::from(frequency)) as u64;
        }
        words[4] = self.peak_kib;
        words[8] = self.minor_faults;
        words[11] = self.input_blocks;
        words[12] = self.output_blocks;
        words[16] = self.voluntary;
        words[17] = self.involuntary;
        let encoded = words.map(u64::to_le_bytes);
        memory.check(address, encoded.as_flattened().len(), true)?;
        memory.write(address, encoded.as_flattened())
    }
}

const SIGPIPE: i32 = 13;
const SIGCHLD: usize = 17;

#[derive(Clone)]
struct FsContext {
    cwd: Arc<OpenFileDescription>,
    umask: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Creds {
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub groups: Arc<[u32]>,
}

impl Creds {
    fn fs_creds(&self) -> FsCreds {
        FsCreds {
            uid: self.euid,
            gid: self.egid,
            groups: self.groups.clone(),
        }
    }

    fn in_group(&self, gid: u32) -> bool {
        self.egid == gid || self.groups.contains(&gid)
    }

    fn exec_transition(&self, meta: &Metadata, no_new_privs: bool, nosuid: bool) -> (Self, u8) {
        let mut creds = self.clone();
        if !no_new_privs && !nosuid {
            if meta.mode & 0o4000 != 0 {
                creds.euid = meta.uid;
            }
            if meta.mode & 0o2010 == 0o2010 {
                creds.egid = meta.gid;
            }
        }
        creds.suid = creds.euid;
        creds.sgid = creds.egid;
        let readable = creds.fs_creds().check_access(meta, MAY_READ).is_ok();
        let dumpable = u8::from(creds.euid == creds.uid && creds.egid == creds.gid && readable);
        (creds, dumpable)
    }
}

#[derive(Default)]
struct DeadThreads {
    usage: Usage,
    children: Usage,
    leader_status: Option<i32>,
}

struct Task {
    pid: usize,
    tgid: usize,
    parent: usize,
    group: usize,
    creds: Creds,
    did_exec: bool,
    exit_signal: usize,
    files: Rc<ProcessFiles>,
    mount_ns: Arc<MountNamespace>,
    context: UserContext,
    memory: Rc<RefCell<Memory>>,
    fds: Fds,
    fs_context: Rc<RefCell<FsContext>>,
    dead_threads: Rc<RefCell<DeadThreads>>,
    stack_limit: Rc<Cell<[usize; 2]>>,
    rlimits: Rc<RefCell<[[usize; 2]; 16]>>,
    clear_tid: usize,
    robust_list: usize,
    signal_mask: u64,
    signal_actions: Rc<RefCell<BTreeMap<usize, UserSignalAction>>>,
    group_signals: Rc<RefCell<signal::GroupSignals>>,
    pending: signal::Signals,
    claimed: Option<signal::Info>,
    restore_mask: Option<u64>,
    altstack: [usize; 3],
    sched_policy: i32,
    sched_priority: i32,
    sched_deadline_params: [u64; 3],
    sched_reset_on_fork: bool,
    rr_ticks: u64,
    comm: [u8; 16],
    exe_path: String,
    pdeathsig: i32,
    dumpable: u8,
    no_new_privs: bool,
    sem_undo_id: Rc<usize>,
    usage: Usage,
    children_usage: Usage,
}

impl SchedEntity for Task {
    fn pid(&self) -> usize {
        self.pid
    }

    fn sched_class(&self) -> SchedRank {
        SchedRank::from_policy(self.sched_policy, self.sched_priority)
    }

    fn sched_policy(&self) -> i32 {
        self.sched_policy
    }
}

impl Task {
    fn sync_memory_limits(&self) {
        // CLONE_VM 可跨线程组共享地址空间，扩栈时使用当前任务的限制和权限。
        let mut memory = self.memory.borrow_mut();
        memory.set_rlimits(self.rlimits.clone());
        memory.set_stack_limit(self.stack_limit.clone());
        memory.set_privileged(self.creds.euid == 0);
    }

    fn fs_creds(&self) -> FsCreds {
        self.creds.fs_creds()
    }

    fn real_fs_creds(&self) -> FsCreds {
        FsCreds {
            uid: self.creds.uid,
            gid: self.creds.gid,
            groups: self.creds.groups.clone(),
        }
    }

    fn vfs(&self) -> Vfs {
        Vfs::from_namespace(self.mount_ns.clone())
    }

    // 每次从任务当前的挂载命名空间构建路径视图。
    fn volume(&self) -> BootVolume {
        BootVolume {
            vfs: self.vfs(),
            files: self.files.clone(),
        }
    }

    fn uses_timeslice(&self) -> bool {
        !matches!(self.sched_policy, SCHED_FIFO | SCHED_DEADLINE)
    }

    fn signal_action(&self, signal: usize) -> UserSignalAction {
        self.signal_actions
            .borrow()
            .get(&signal)
            .copied()
            .unwrap_or_default()
    }

    fn auto_reap_children(&self) -> bool {
        let action = self.signal_action(SIGCHLD);
        action.handler == 1 || action.flags & abi::SA_NOCLDWAIT != 0
    }

    fn path(&self, dirfd: usize, raw: &str) -> Result<TaskPath> {
        if raw.is_empty() {
            return Err(ENOENT);
        }
        if raw.split('/').any(|part| part.len() > 255) {
            return Err(ENAMETOOLONG);
        }
        let dir = if raw.starts_with('/') {
            None
        } else if dirfd as i32 == -100 {
            Some(self.fs_context.borrow().cwd.clone())
        } else {
            let file = self.fds.get(dirfd as u32 as usize)?;
            let node = file.any_node()?;
            if node.kind() != NodeKind::Directory {
                return Err(ENOTDIR);
            }
            Some(node.clone())
        };

        let name = raw.to_string();
        let mut proc_path = None;
        if let Some(dir) = &dir
            && dir.belongs_to(&self.mount_ns)
            && let Ok(path) = dir.directory_path(&self.mount_ns)
            && (path == "/proc"
                || path.starts_with("/proc/")
                || (path == "/" && raw.starts_with("proc/")))
        {
            proc_path = Some(format!("{}/{name}", path.trim_end_matches('/')));
        }
        Ok(TaskPath {
            dir,
            name,
            proc_path,
        })
    }

    fn finish(&mut self, value: isize) {
        self.context.set_result(value);
        self.context.finish_syscall();
    }
}

struct TaskPath {
    dir: Option<Arc<OpenFileDescription>>,
    name: String,
    proc_path: Option<String>,
}

impl TaskPath {
    fn base(&self) -> PathBase<'_> {
        self.dir.as_ref().map_or(PathBase::Root, PathBase::Dir)
    }

    fn proc_name(&self) -> &str {
        self.proc_path.as_deref().unwrap_or(&self.name)
    }

    fn proc_exe_tgid(&self, self_tgid: usize) -> Option<usize> {
        let mid = self
            .proc_name()
            .strip_prefix("/proc/")?
            .strip_suffix("/exe")?;
        if mid == "self" {
            Some(self_tgid)
        } else {
            mid.parse().ok()
        }
    }

    fn absolute(name: String) -> Self {
        Self {
            dir: None,
            name,
            proc_path: None,
        }
    }
}

enum Wait {
    Read(usize),
    /// 阻塞 connect：等握手定下来（成功或失败）。
    Connect(usize),
    PipeWrite(usize),
    SyslogRead(usize, usize),
    Pending(Pending),
    Child(ChildWait),
    Vfork(usize),
    Until(u64, usize),
    Suspend,
    Futex(futex::FutexWait),
    FileLock {
        key: (usize, u64),
        l_type: i16,
        start: u64,
        end: u64,
    },
    Stopped,
    SignalSet(u64, usize, Option<u64>),
    MsgSend(sysv_ipc::PendingMsgSend),
    MsgRecv(sysv_ipc::PendingMsgRecv),
    SemOp(sysv_ipc::PendingSemOp),
}

impl Wait {
    fn external_wakeup(&self, fds: &Fds) -> bool {
        match self {
            Self::Futex(f) => f.deadline.is_some(),
            Self::SemOp(s) => s.deadline.is_some(),
            Self::Until(..) | Self::SignalSet(_, _, Some(_)) => true,
            // socket 的数据靠协议栈轮询到达，时钟 tick 会重新检查，算作有效唤醒源。
            Self::Read(fd) | Self::Connect(fd) => {
                fds.get(*fd).is_ok_and(|f| f.has_external_wakeup())
            }
            Self::Pending(Pending::FdRead(read)) => read.external_wakeup(),
            Self::Pending(Pending::Poll(poll)) => poll.external_wakeup(fds),
            Self::Pending(Pending::Epoll(epoll)) => epoll.external_wakeup(),
            _ => false,
        }
    }
}

enum Pending {
    Write(syscall::PipeWrite),
    EventFdWrite(syscall::EventFdWrite),
    FdRead(syscall::FdRead),
    Poll(poll::WaitSet),
    Epoll(poll::EpollWait),
}

impl Pending {
    fn written(&self) -> usize {
        match self {
            Self::Write(write) => write.written(),
            Self::EventFdWrite(write) => write.written(),
            Self::FdRead(read) => read.progress(),
            Self::Poll(_) | Self::Epoll(_) => 0,
        }
    }
    fn advance(&mut self, task: &mut Task, frequency: u64) -> Result<Option<usize>> {
        match self {
            Self::Write(write) => write.advance(task),
            Self::EventFdWrite(write) => write.advance(task),
            Self::FdRead(read) => read.advance(task),
            Self::Poll(poll) => poll.advance(task, frequency),
            Self::Epoll(epoll) => epoll.advance(task),
        }
    }

    fn start(mut self, task: &mut Task, frequency: u64) -> Result<Action> {
        Ok(match self.advance(task, frequency)? {
            Some(n) => Action::Return(n),
            None => Action::Block(Wait::Pending(self)),
        })
    }
}

enum Action {
    Return(usize),
    Yield,
    Restored,
    Exec,
    Block(Wait),
    Exit(i32),
    ExitThread(i32),
}

struct Zombie {
    uid: u32,
    pid: usize,
    parent: usize,
    group: usize,
    did_exec: bool,
    exit_signal: usize,
    status: i32,
    total_usage: Usage,
}

struct Scheduler {
    timer: Timer,
    ready: RunQueue<Task>,
    blocked: Vec<(Task, Wait)>,
    zombies: Vec<Zombie>,
    next_pid: usize,
    preemptions: usize,
    trace: bool,
    sysv: sysv_ipc::SysvIpcTable,
}

#[derive(Clone, Copy)]
struct ChildWait {
    selector: isize,
    options: u32,
    exited: bool,
}

impl ChildWait {
    fn job_status(self, child: &Task) -> Option<i32> {
        child.group_signals.borrow().wait_status.filter(|s| {
            let flag = if *s == 0xffff {
                abi::WCONTINUED
            } else {
                abi::WUNTRACED
            };
            self.options & flag != 0
        })
    }

    fn matches(self, pid: usize, pgid: usize, exit_signal: usize, parent_group: usize) -> bool {
        if self.options & abi::WALL == 0
            && (self.options & abi::WCLONE != 0) != (exit_signal != SIGCHLD)
        {
            return false;
        }
        match self.selector {
            -1 => true,
            0 => pgid == parent_group,
            n if n > 0 => pid == n as usize,
            n => pgid == n.unsigned_abs(),
        }
    }
}

impl Scheduler {
    fn live(&self) -> impl Iterator<Item = &Task> {
        self.ready.iter().chain(self.blocked.iter().map(|(t, _)| t))
    }

    pub(super) fn live_task_by_tgid(&self, tgid: usize) -> Option<&Task> {
        let mut fallback = None;
        for task in self.live() {
            if task.tgid == tgid {
                if task.pid == tgid {
                    return Some(task);
                }
                if fallback.is_none() {
                    fallback = Some(task);
                }
            }
        }
        fallback
    }

    pub(super) fn with_proc_view<R>(&self, caller: &Task, f: impl FnOnce() -> R) -> R {
        runtime::with_proc_view(self, caller, f)
    }

    pub(super) fn resolve_external_fd(
        &self,
        caller: &Task,
        pid: Option<u64>,
        target_fd: usize,
    ) -> Result<Rc<fd::OpenFile>> {
        let target_tgid = match pid {
            None => caller.tgid,
            Some(p) => usize::try_from(p).map_err(|_| ENOENT)?,
        };
        let target = self.check_proc_ptrace_read(caller, target_tgid)?;
        target.fds.get(target_fd).map_err(|_| ENOENT)
    }

    pub(super) fn check_proc_ptrace_read<'a>(
        &'a self,
        caller: &'a Task,
        target_tgid: usize,
    ) -> Result<&'a Task> {
        if target_tgid == caller.tgid {
            return Ok(if caller.pid == target_tgid {
                caller
            } else {
                self.live_task_by_tgid(target_tgid).unwrap_or(caller)
            });
        }
        let target = self.live_task_by_tgid(target_tgid).ok_or(ENOENT)?;
        let Creds {
            uid,
            euid,
            suid,
            gid,
            egid,
            sgid,
            ..
        } = target.creds;
        if caller.creds.euid == 0
            || (target.dumpable == 1
                && [uid, euid, suid] == [caller.creds.euid; 3]
                && [gid, egid, sgid] == [caller.creds.egid; 3])
        {
            Ok(target)
        } else {
            Err(EACCES)
        }
    }

    fn flush_parent_notices(&mut self, running: Option<&Task>) -> bool {
        let notices: Vec<_> = self
            .live()
            .chain(running)
            .filter_map(|t| {
                t.group_signals
                    .borrow_mut()
                    .parent_notice
                    .take()
                    .map(|status| (t.parent, t.tgid, status))
            })
            .collect();
        for &(parent_pid, child_pid, status) in &notices {
            if let Some(parent) = self.live().chain(running).find(|t| t.tgid == parent_pid)
                && parent.signal_action(SIGCHLD).flags & abi::SA_NOCLDSTOP == 0
            {
                parent
                    .queue_group_signal(signal::Info::child(child_pid, status))
                    .expect("standard SIGCHLD");
            }
        }
        !notices.is_empty()
    }

    fn wake(&mut self, mut running: Option<&mut Task>) -> bool {
        let mut i = 0;
        let mut wrote = self.flush_parent_notices(running.as_deref());
        let mut timer_updates = signal::TimerUpdates::default();
        while i < self.blocked.len() {
            let (proc_ns, thread_ns) = self.task_cpu_clocks_ns(&self.blocked[i].0);
            let group_mask = self.group_blocked_mask(self.blocked[i].0.tgid, running.as_deref());
            let (task, wait) = &mut self.blocked[i];
            task.sync_memory_limits();
            let more = task.update_timer(proc_ns, thread_ns, group_mask);
            timer_updates.directed.extend(more.directed);
            timer_updates.stop_cont.extend(more.stop_cont);
            timer_updates.changed |= more.changed;
            wrote |= more.changed;
            let wanted_signal =
                matches!(wait, Wait::SignalSet(set, ..) if task.pending_mask() & *set != 0);
            if !wanted_signal
                && !matches!(wait, Wait::Vfork(_) | Wait::Stopped)
                && task.consume_default_stop()
            {
                wrote = true;
            }
            let stopped = task.group_signals.borrow().stopped;
            let interrupt = !stopped
                && !wanted_signal
                && !matches!(wait, Wait::Vfork(_) | Wait::Stopped)
                && task.next_signal().is_some();
            let ready = if stopped {
                false
            } else if interrupt {
                task.claim_interrupt();
                task.interrupt_wait(wait, self.timer.frequency);
                true
            } else {
                match wait {
                    Wait::Read(fd) => !task.fds.get(*fd).is_ok_and(|f| !f.read_ready()),
                    Wait::Connect(fd) => !task.fds.get(*fd).is_ok_and(|f| !f.connect_settled()),
                    Wait::PipeWrite(fd) => !task
                        .fds
                        .get(*fd)
                        .is_ok_and(|f| matches!(f.pipe_space(), Some(Ok(0)))),
                    Wait::SyslogRead(buf, len) => {
                        if crate::klog::size_unread() == 0 {
                            false
                        } else {
                            match syscall::read_syslog(
                                task,
                                *buf,
                                *len,
                                crate::klog::SYSLOG_ACTION_READ,
                            ) {
                                Ok(0) => false,
                                Ok(n) => {
                                    task.finish(n as isize);
                                    true
                                }
                                Err(e) => {
                                    task.finish(-e);
                                    true
                                }
                            }
                        }
                    }
                    Wait::Until(until, _) => {
                        if hal::read_time() >= *until {
                            task.finish(0);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::Futex(f) => {
                        if f.deadline.is_some_and(|t| hal::read_time() >= t) {
                            task.finish(-ETIMEDOUT);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::FileLock {
                        key,
                        l_type,
                        start,
                        end,
                    } => {
                        if task
                            .files
                            .locks
                            .set_lock(*key, task.tgid, *l_type, *start, *end)
                            .is_ok()
                        {
                            task.finish(0);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::MsgSend(p) => match self.sysv.try_msgsnd(
                        p.msqid,
                        p.mtype,
                        &p.data,
                        &task.creds,
                        task.tgid,
                        true,
                    ) {
                        Ok(true) => {
                            wrote = true;
                            task.finish(0);
                            true
                        }
                        Ok(false) => false,
                        Err(e) => {
                            task.finish(-e);
                            true
                        }
                    },
                    Wait::MsgRecv(p) => {
                        let res = self.sysv.try_msgrcv(
                            &task.memory.borrow(),
                            p.msqid,
                            p.msgp,
                            p.msgsz,
                            p.msgtyp,
                            p.msgflg,
                            &task.creds,
                            task.tgid,
                            true,
                        );
                        match res {
                            Ok(Some(n)) => {
                                wrote = true;
                                task.finish(n as isize);
                                true
                            }
                            Ok(None) => false,
                            Err(e) => {
                                task.finish(-e);
                                true
                            }
                        }
                    }
                    Wait::SemOp(p) => {
                        match self.sysv.try_semop(
                            p.semid,
                            &p.ops,
                            &task.creds,
                            task.tgid,
                            *task.sem_undo_id,
                            true,
                        ) {
                            Ok(sysv_ipc::SemOpOutcome::Done) => {
                                wrote = true;
                                task.finish(0);
                                true
                            }
                            Ok(sysv_ipc::SemOpOutcome::Blocked { num, for_zero }) => {
                                p.blocked_num = num;
                                p.blocked_for_zero = for_zero;
                                if p.deadline.is_some_and(|d| hal::read_time() >= d) {
                                    task.finish(-EAGAIN);
                                    true
                                } else {
                                    false
                                }
                            }
                            Err(e) => {
                                task.finish(-e);
                                true
                            }
                        }
                    }
                    Wait::Suspend => false,
                    Wait::Stopped => !task.group_signals.borrow().stopped,
                    Wait::SignalSet(set, info, end) => {
                        if let Some(signal) = task.take_matching(*set) {
                            let result = task.write_siginfo(*info, signal);
                            task.finish(result.map_or_else(|e| -e, |n| n as isize));
                            true
                        } else if end.is_some_and(|d| hal::read_time() >= d) {
                            task.finish(-EAGAIN);
                            true
                        } else {
                            false
                        }
                    }
                    Wait::Pending(op) => {
                        let before = op.written();
                        let result = op.advance(task, self.timer.frequency);
                        wrote |= op.written() != before;
                        match result {
                            Ok(None) => false,
                            Ok(Some(n)) => {
                                task.finish(n as isize);
                                true
                            }
                            Err(e) => {
                                task.finish(-e);
                                true
                            }
                        }
                    }
                    Wait::Child(wanted) => {
                        let (parent_pid, parent_group, wanted) = (task.tgid, task.group, *wanted);
                        let matches = |parent, pid, group, signal| {
                            parent == parent_pid && wanted.matches(pid, group, signal, parent_group)
                        };
                        let mut children = self
                            .live()
                            .chain(running.as_deref())
                            .filter(|t| matches(t.parent, t.tgid, t.group, t.exit_signal))
                            .peekable();
                        (wanted.exited
                            && self
                                .zombies
                                .iter()
                                .any(|z| matches(z.parent, z.pid, z.group, z.exit_signal)))
                            || children.peek().is_none()
                            || children.any(|t| wanted.job_status(t).is_some())
                    }
                    Wait::Vfork(_) => false,
                }
            };
            if stopped {
                runtime::set_task_state(&self.blocked[i].0, runtime::STOPPED);
            } else if !ready {
                runtime::set_task_state(&self.blocked[i].0, runtime::SLEEPING);
            }
            if ready {
                let (task, _) = self.blocked.remove(i);
                self.enqueue_woken(task);
            } else {
                i += 1;
            }
        }
        wrote |= self.dispatch_timer_updates(timer_updates, running.as_deref_mut());
        wrote |= self.flush_parent_notices(running.as_deref());
        if let Some(task) = running {
            task.sync_memory_limits();
        }
        wrote
    }

    fn enqueue_woken(&mut self, mut task: Task) {
        task.rr_ticks = self.timer.slice();
        runtime::set_task_state(&task, runtime::RUNNING);
        self.ready.push_back(task);
    }

    fn release_vfork(&mut self, child: usize) {
        if let Some(i) = self
            .blocked
            .iter()
            .position(|(_, w)| matches!(w, Wait::Vfork(pid) if *pid == child))
        {
            let (task, _) = self.blocked.remove(i);
            self.enqueue_woken(task);
        }
    }

    fn fork(&mut self, task: &Task, args: [usize; 6]) -> Result<Action> {
        let (policy, priority, deadline_params) = if task.sched_reset_on_fork {
            (SCHED_NORMAL, 0, [0; 3])
        } else {
            (
                task.sched_policy,
                task.sched_priority,
                task.sched_deadline_params,
            )
        };
        let [flags, sp, parent_tid, tls, child_tid, _] = args;
        const VFORK_VM: usize = abi::CLONE_VFORK | abi::CLONE_VM;
        const SETTLS: usize = 0x0008_0000;
        const PARENT_SETTID: usize = 0x0010_0000;
        const CHILD_CLEARTID: usize = 0x0020_0000;
        const CHILD_SETTID: usize = 0x0100_0000;
        const SIGHAND: usize = 0x800;
        const THREAD: usize = 0x10000;
        const SYSVSEM: usize = 0x40000;
        // musl 仍传入已废弃、在 Linux 上无效果的 CLONE_DETACHED。
        const DETACHED: usize = 0x400000;
        let vf = flags & abi::CLONE_VFORK != 0;
        let thread = flags & THREAD != 0;
        let vm = flags & abi::CLONE_VM != 0;
        let sighand = flags & SIGHAND != 0;
        let exit_signal = flags & abi::CSIGNAL;
        let new_mount_ns = flags & abi::CLONE_NEWNS != 0;
        if flags
            & !(abi::CSIGNAL
                | VFORK_VM
                | SETTLS
                | PARENT_SETTID
                | CHILD_CLEARTID
                | CHILD_SETTID
                | abi::CLONE_FS
                | abi::CLONE_FILES
                | abi::CLONE_NEWNS
                | SIGHAND
                | THREAD
                | SYSVSEM
                | DETACHED)
            != 0
            || new_mount_ns && flags & abi::CLONE_FS != 0
            || (vf || sighand) && !vm
            || thread && (!sighand || vf || exit_signal != 0)
            || !matches!(exit_signal, 0 | SIGCHLD)
        {
            return Err(EINVAL);
        }
        if new_mount_ns && task.creds.euid != 0 {
            return Err(EPERM);
        }
        if task.creds.uid != 0 && task.creds.euid != 0 {
            let uid = task.creds.uid;
            let count = 1
                + self.live().filter(|t| t.creds.uid == uid).count()
                + self.zombies.iter().filter(|z| z.uid == uid).count();
            if count >= task.rlimits.borrow()[abi::RLIMIT_NPROC][0] {
                return Err(EAGAIN);
            }
        }
        self.ready
            .try_reserve_one(SchedRank::from_policy(policy, priority))
            .map_err(|_| EAGAIN)?;
        for (bit, ptr) in [(PARENT_SETTID, parent_tid), (CHILD_SETTID, child_tid)] {
            if flags & bit != 0 {
                task.memory.borrow().check(ptr, 4, true)?;
            }
        }
        let child_rlimits = if thread {
            task.rlimits.clone()
        } else {
            Rc::new(RefCell::new(*task.rlimits.borrow()))
        };
        let memory = if vm {
            task.memory.clone()
        } else {
            let mut memory = task.memory.borrow().fork()?;
            memory.set_rlimits(child_rlimits.clone());
            memory.set_privileged(task.creds.euid == 0);
            Rc::new(RefCell::new(memory))
        };
        let pid = self.next_pid;
        let next = pid
            .checked_add(1)
            .filter(|p| *p <= i32::MAX as usize)
            .ok_or(EAGAIN)?;
        let mut context = task.context.clone();
        if flags & SETTLS != 0 {
            context.set_tls(tls);
        }
        if sp != 0 {
            context.set_stack(sp);
        }
        context.set_result(0);
        context.finish_syscall();
        if flags & CHILD_SETTID != 0 {
            memory
                .borrow()
                .write(child_tid, &(pid as i32).to_le_bytes())?;
        }
        if flags & PARENT_SETTID != 0 {
            task.memory
                .borrow()
                .write(parent_tid, &(pid as i32).to_le_bytes())?;
        }
        let child_stack_limit = if thread {
            task.stack_limit.clone()
        } else {
            let limit = Rc::new(Cell::new(task.stack_limit.get()));
            if !vm {
                memory.borrow_mut().set_stack_limit(limit.clone());
            }
            limit
        };
        if !vm {
            task.files.shm.on_fork(&memory.borrow(), task.tgid);
        }
        self.next_pid = next;
        let mount_ns = if new_mount_ns {
            task.mount_ns.clone_namespace()
        } else {
            task.mount_ns.clone()
        };
        let fs_context = if flags & abi::CLONE_FS != 0 {
            task.fs_context.clone()
        } else {
            let mut ctx = task.fs_context.borrow().clone();
            if new_mount_ns {
                ctx.cwd = mount_ns.rebind_cwd(&task.mount_ns, &ctx.cwd);
            }
            Rc::new(RefCell::new(ctx))
        };
        let child = Task {
            pid,
            tgid: if thread { task.tgid } else { pid },
            parent: if thread { task.parent } else { task.tgid },
            group: task.group,
            creds: task.creds.clone(),
            did_exec: thread && task.did_exec,
            exit_signal: if thread {
                task.exit_signal
            } else {
                exit_signal
            },
            files: task.files.clone(),
            mount_ns,
            context,
            memory,
            fds: if flags & abi::CLONE_FILES != 0 {
                task.fds.clone()
            } else {
                task.fds.fork_copy()
            },
            fs_context,
            stack_limit: child_stack_limit,
            rlimits: child_rlimits,
            dead_threads: if thread {
                task.dead_threads.clone()
            } else {
                Rc::default()
            },
            robust_list: 0,
            clear_tid: if flags & CHILD_CLEARTID != 0 {
                child_tid
            } else {
                0
            },
            signal_mask: task.signal_mask,
            signal_actions: if sighand {
                task.signal_actions.clone()
            } else {
                Rc::new(RefCell::new(task.signal_actions.borrow().clone()))
            },
            group_signals: if thread {
                task.group_signals.clone()
            } else {
                Rc::default()
            },
            pending: signal::Signals::default(),
            claimed: None,
            restore_mask: None,
            altstack: if vm && !vf { [0, 2, 0] } else { task.altstack },
            sched_policy: policy,
            sched_priority: priority,
            sched_deadline_params: deadline_params,
            sched_reset_on_fork: false,
            rr_ticks: self.timer.slice(),
            comm: task.comm,
            exe_path: task.exe_path.clone(),
            pdeathsig: 0,
            dumpable: task.dumpable,
            no_new_privs: task.no_new_privs,
            sem_undo_id: if flags & SYSVSEM != 0 {
                task.sem_undo_id.clone()
            } else {
                Rc::new(pid)
            },
            usage: Usage::default(),
            children_usage: Usage::default(),
        };
        if thread {
            runtime::add_thread(task.tgid);
        } else {
            runtime::register_task(&child);
        }
        self.ready.push_back(child);
        if vf {
            Ok(Action::Block(Wait::Vfork(pid)))
        } else {
            Ok(Action::Return(pid))
        }
    }

    fn wait4(&mut self, task: &mut Task, args: [usize; 6]) -> Result<Action> {
        let [wanted, address, flags, usage, _, _] = args;
        let flags = flags as u32;
        if flags & !(abi::WNOHANG | abi::WUNTRACED | abi::WCONTINUED | abi::WCLONE | abi::WALL) != 0
        {
            return Err(EINVAL);
        }
        let wanted = ChildWait {
            selector: wanted as i32 as isize,
            options: flags,
            exited: true,
        };
        let matches = |pid, group, signal| wanted.matches(pid, group, signal, task.group);
        if let Some(i) = self
            .zombies
            .iter()
            .position(|z| z.parent == task.tgid && matches(z.pid, z.group, z.exit_signal))
        {
            let z = &self.zombies[i];
            let m = task.memory.borrow();
            if address != 0 {
                m.check(address, 4, true)?;
            }
            if usage != 0 {
                z.total_usage.write(&m, usage, self.timer.frequency)?;
            }
            if address != 0 {
                m.write(address, &z.status.to_le_bytes())?;
            }
            let child = self.zombies.swap_remove(i);
            runtime::unregister_tgid(child.pid);
            task.children_usage.accumulate(child.total_usage);
            return Ok(Action::Return(child.pid));
        }
        let mut children = self
            .live()
            .filter(|t| t.parent == task.tgid && matches(t.tgid, t.group, t.exit_signal))
            .peekable();
        if children.peek().is_none() {
            return Err(ECHILD);
        }
        for child in children {
            if let Some(status) = wanted.job_status(child) {
                let m = task.memory.borrow();
                if address != 0 {
                    m.check(address, 4, true)?;
                }
                if usage != 0 {
                    let mut total = self.group_usage(child, false);
                    total.accumulate(self.group_usage(child, true));
                    total.write(&m, usage, self.timer.frequency)?;
                }
                if address != 0 {
                    m.write(address, &status.to_le_bytes())?;
                }
                child.group_signals.borrow_mut().wait_status = None;
                return Ok(Action::Return(child.tgid));
            }
        }
        if flags & abi::WNOHANG != 0 {
            Ok(Action::Return(0))
        } else {
            Ok(Action::Block(Wait::Child(wanted)))
        }
    }

    fn waitid(&mut self, task: &mut Task, args: [usize; 6]) -> Result<Action> {
        const P_ALL: usize = 0;
        const P_PID: usize = 1;
        const P_PGID: usize = 2;
        const WEXITED: u32 = 4;
        const WNOWAIT: u32 = 0x0100_0000;
        let [idtype, id, infop, options, usage, _] = args;
        let options = options as u32;
        let valid_opts = abi::WNOHANG | abi::WUNTRACED | WEXITED | abi::WCONTINUED | WNOWAIT;
        if options & !valid_opts != 0 || options & (abi::WUNTRACED | WEXITED | abi::WCONTINUED) == 0
        {
            return Err(EINVAL);
        }
        let selector = match idtype {
            P_ALL => -1isize,
            P_PID => {
                if id == 0 || id > i32::MAX as usize {
                    return Err(EINVAL);
                }
                id as isize
            }
            P_PGID => {
                if id > i32::MAX as usize {
                    return Err(EINVAL);
                }
                if id == 0 { 0 } else { -(id as isize) }
            }
            _ => return Err(EINVAL),
        };
        let wanted = ChildWait {
            selector,
            options: (options & (abi::WNOHANG | abi::WUNTRACED | abi::WCONTINUED)) | abi::WALL,
            exited: options & WEXITED != 0,
        };
        let matches = |pid, group, signal| wanted.matches(pid, group, signal, task.group);
        let encode_siginfo = |pid: usize, status: i32| -> [u8; 128] {
            let (code, val) = if status == 0xffff {
                (6i32, 18i32) // CLD_CONTINUED, SIGCONT
            } else if status & 0xff == 0x7f {
                (5, status >> 8) // CLD_STOPPED
            } else if status & 0x7f == 0 {
                (1, status >> 8) // CLD_EXITED
            } else {
                (2, status & 0x7f) // CLD_KILLED
            };
            let mut buf = [0u8; 128];
            buf[0..4].copy_from_slice(&(SIGCHLD as i32).to_le_bytes());
            buf[8..12].copy_from_slice(&code.to_le_bytes());
            buf[16..20].copy_from_slice(&(pid as i32).to_le_bytes());
            buf[24..28].copy_from_slice(&val.to_le_bytes());
            buf
        };
        if options & WEXITED != 0
            && let Some(i) = self
                .zombies
                .iter()
                .position(|z| z.parent == task.tgid && matches(z.pid, z.group, z.exit_signal))
        {
            let z = &self.zombies[i];
            let m = task.memory.borrow();
            if infop != 0 {
                m.check(infop, 128, true)?;
            }
            if usage != 0 {
                z.total_usage.write(&m, usage, self.timer.frequency)?;
            }
            if infop != 0 {
                m.write(infop, &encode_siginfo(z.pid, z.status))?;
            }
            if options & WNOWAIT == 0 {
                let child = self.zombies.swap_remove(i);
                runtime::unregister_tgid(child.pid);
                task.children_usage.accumulate(child.total_usage);
            }
            return Ok(Action::Return(0));
        }
        let mut children = self
            .live()
            .filter(|t| t.parent == task.tgid && matches(t.tgid, t.group, t.exit_signal))
            .peekable();
        if children.peek().is_none() {
            return Err(ECHILD);
        }
        for child in children {
            if let Some(status) = wanted.job_status(child) {
                let m = task.memory.borrow();
                if infop != 0 {
                    m.check(infop, 128, true)?;
                }
                if usage != 0 {
                    let mut total = self.group_usage(child, false);
                    total.accumulate(self.group_usage(child, true));
                    total.write(&m, usage, self.timer.frequency)?;
                }
                if infop != 0 {
                    m.write(infop, &encode_siginfo(child.tgid, status))?;
                }
                if options & WNOWAIT == 0 {
                    child.group_signals.borrow_mut().wait_status = None;
                }
                return Ok(Action::Return(0));
            }
        }
        if options & abi::WNOHANG != 0 {
            if infop != 0 {
                task.memory.borrow().write(infop, &[0u8; 128])?;
            }
            Ok(Action::Return(0))
        } else {
            Ok(Action::Block(Wait::Child(wanted)))
        }
    }

    fn check_cpu_rlimit(&self, task: &Task, running: Option<&Task>) {
        let [soft, hard] = task.rlimits.borrow()[abi::RLIMIT_CPU];
        if soft == usize::MAX && hard == usize::MAX {
            return;
        }
        let mut usage = self.group_usage(task, false);
        if let Some(running) =
            running.filter(|running| running.tgid == task.tgid && running.pid != task.pid)
        {
            usage.accumulate(running.usage);
        }
        let total_ticks = u128::from(usage.user) + u128::from(usage.system);
        let hz = u128::from(self.timer.frequency.max(1));
        let reached = |seconds: u128| {
            if seconds == 0 {
                total_ticks > 0
            } else {
                total_ticks >= seconds.saturating_mul(hz)
            }
        };
        if hard != usize::MAX && reached(hard as u128) {
            let _ = task.queue_group_signal(signal::Info::kernel(abi::SIGKILL));
            return;
        }
        if soft != usize::MAX && reached(soft as u128) {
            let _ = task.queue_group_signal(signal::Info::kernel(abi::SIGXCPU));
            let next_soft = ((total_ticks / hz) as usize)
                .saturating_add(1)
                .min(hard.min(usize::MAX - 1));
            if soft < next_soft {
                task.rlimits.borrow_mut()[abi::RLIMIT_CPU][0] = next_soft;
            }
        }
    }

    fn group_usage(&self, current: &Task, children: bool) -> Usage {
        let dead = current.dead_threads.borrow();
        let mut sum = if children { dead.children } else { dead.usage };
        for t in core::iter::once(current).chain(
            self.live()
                .filter(|t| t.tgid == current.tgid && t.pid != current.pid),
        ) {
            sum.accumulate(if children { t.children_usage } else { t.usage });
        }
        sum
    }

    pub(super) fn task_cpu_clocks_ns(&self, current: &Task) -> (u64, u64) {
        self.task_cpu_clocks_ns_for_tid(current, current.pid)
    }

    pub(super) fn task_cpu_clocks_ns_for_tid(
        &self,
        current: &Task,
        owner_tid: usize,
    ) -> (u64, u64) {
        let sum = self.group_usage(current, false);
        let thread_usage = if owner_tid == current.pid {
            current.usage
        } else {
            self.live()
                .find(|t| t.pid == owner_tid && t.tgid == current.tgid)
                .map_or(Usage::default(), |t| t.usage)
        };
        (
            signal::cpu_ticks_to_ns(sum.user.saturating_add(sum.system)),
            signal::cpu_ticks_to_ns(thread_usage.user.saturating_add(thread_usage.system)),
        )
    }

    fn end_thread(&mut self, task: &Task) {
        self.release_vfork(task.pid);
        self.release_thread_words(task);
        if Rc::strong_count(&task.sem_undo_id) == 1 {
            self.sysv.on_undo_exit(*task.sem_undo_id, task.tgid);
        }
        let final_cpu_ns =
            signal::cpu_ticks_to_ns(task.usage.user.saturating_add(task.usage.system));
        task.freeze_thread_cpu_timers(final_cpu_ns);
        let mut dead = task.dead_threads.borrow_mut();
        dead.usage.accumulate(task.usage);
        dead.children.accumulate(task.children_usage);
    }

    fn end_peers(&mut self, tgid: usize) {
        loop {
            let member = if let Some(task) = self.ready.remove_where(|t| t.tgid == tgid) {
                Some(task)
            } else {
                self.blocked
                    .iter()
                    .position(|(t, _)| t.tgid == tgid)
                    .map(|i| self.blocked.swap_remove(i).0)
            };
            let Some(member) = member else { break };
            self.end_thread(&member);
        }
    }

    fn exit_task(&mut self, task: Task, status: i32, whole_group: bool) -> Option<i32> {
        if whole_group {
            self.end_peers(task.tgid);
        }
        self.end_thread(&task);
        if task.pid == task.tgid {
            task.dead_threads.borrow_mut().leader_status = Some(status);
        }
        if Rc::strong_count(&task.memory) == 1 {
            task.files
                .shm
                .detach_all(&mut task.memory.borrow_mut(), task.tgid);
        }
        let peer = |t: &&Task| t.tgid == task.tgid;
        let survivor = self
            .ready
            .iter()
            .find(peer)
            .map(|t| (t, runtime::RUNNING))
            .or_else(|| {
                self.blocked.iter().map(|(t, _)| t).find(peer).map(|t| {
                    let state = if t.group_signals.borrow().stopped {
                        runtime::STOPPED
                    } else {
                        runtime::SLEEPING
                    };
                    (t, state)
                })
            });
        if let Some((survivor, state)) = survivor {
            runtime::remove_thread(&task, survivor, state);
        }
        drop(task.memory);
        let _ = task.files.mappings.reap();
        if survivor.is_some() {
            return None;
        }
        task.files.locks.release_pid(task.tgid);
        let status = if whole_group {
            status
        } else {
            task.dead_threads.borrow().leader_status.unwrap_or(status)
        };
        if task.tgid == 1 {
            runtime::unregister_tgid(1);
            return Some(status);
        }
        for child in self
            .ready
            .iter_mut()
            .chain(self.blocked.iter_mut().map(|(t, _)| t))
        {
            if child.parent == task.tgid {
                child.parent = 1;
                runtime::reparent(child.tgid, 1);
                child.exit_signal = SIGCHLD;
                if child.pdeathsig > 0 {
                    let _ =
                        child.queue_group_signal(signal::Info::kernel(child.pdeathsig as usize));
                }
            }
        }
        let init_auto_reaps = self.live().any(|t| t.tgid == 1 && t.auto_reap_children());
        self.zombies.retain_mut(|z| {
            if z.parent == task.tgid {
                z.parent = 1;
                z.exit_signal = SIGCHLD;
                if init_auto_reaps {
                    runtime::unregister_tgid(z.pid);
                    return false;
                }
                runtime::reparent(z.pid, 1);
            }
            true
        });
        if task.exit_signal == SIGCHLD
            && let Some(parent) = self.live().find(|t| t.tgid == task.parent)
        {
            parent
                .queue_group_signal(signal::Info::child(task.tgid, status))
                .expect("standard SIGCHLD");
        }
        if task.exit_signal == SIGCHLD
            && self
                .live()
                .any(|t| t.tgid == task.parent && t.auto_reap_children())
        {
            runtime::unregister_tgid(task.tgid);
            return None;
        }
        let dead = task.dead_threads.borrow();
        let mut total_usage = dead.usage;
        total_usage.accumulate(dead.children);
        runtime::mark_zombie(task.tgid);
        self.zombies.push(Zombie {
            uid: task.creds.uid,
            pid: task.tgid,
            parent: task.parent,
            group: task.group,
            did_exec: task.did_exec,
            exit_signal: task.exit_signal,
            status,
            total_usage,
        });
        None
    }

    fn run(&mut self) -> Result<i32> {
        loop {
            // 回环栈没有中断，靠调度循环推进；不推进就收不到包、也发不出去。
            crate::net::poll();
            let wrote = self.wake(None);
            let Some(mut task) = self.ready.pop_front() else {
                if !self.blocked.iter().any(|(task, w)| {
                    if task.group_signals.borrow().stopped {
                        task.stopped_wake_timer_deadline(|tid| self.live().any(|t| t.pid == tid))
                            .is_some()
                    } else {
                        w.external_wakeup(&task.fds)
                            || task
                                .timer_deadline(|tid| self.live().any(|t| t.pid == tid))
                                .is_some()
                    }
                }) {
                    hal::console_write_fmt(format_args!(
                        "FocOS deadlock: {} blocked tasks, no wake source\n",
                        self.blocked.len()
                    ));
                    return Err(EDEADLK);
                }
                let alarm = self
                    .blocked
                    .iter()
                    .flat_map(|(task, w)| {
                        if task.group_signals.borrow().stopped {
                            [
                                task.stopped_wake_timer_deadline(|tid| {
                                    self.live().any(|t| t.pid == tid)
                                }),
                                None,
                            ]
                        } else {
                            [
                                task.timer_deadline(|tid| self.live().any(|t| t.pid == tid)),
                                match w {
                                    Wait::Until(d, _) | Wait::SignalSet(_, _, Some(d)) => Some(*d),
                                    Wait::Futex(f) => f.deadline,
                                    Wait::SemOp(s) => s.deadline,
                                    Wait::Read(fd) => task
                                        .fds
                                        .get(*fd)
                                        .ok()
                                        .and_then(|f| f.timer_deadline_ticks()),
                                    Wait::Pending(Pending::FdRead(r)) => r.deadline(),
                                    Wait::Pending(Pending::Poll(p)) => {
                                        p.deadline_with_fds(&task.fds)
                                    }
                                    Wait::Pending(Pending::Epoll(e)) => e.deadline(),
                                    _ => None,
                                },
                            ]
                        }
                    })
                    .flatten()
                    .min();
                // 控制台使用非阻塞 SBI 读取，在下一个时钟 tick 重新检查输入。
                let next = self.timer.next_tick();
                self.timer.idle_until(alarm.unwrap_or(next).min(next));
                continue;
            };
            loop {
                task.sync_memory_limits();
                let (proc_ns, thread_ns) = self.task_cpu_clocks_ns(&task);
                let group_mask = self.group_blocked_mask(task.tgid, Some(&task));
                let updates = task.update_timer(proc_ns, thread_ns, group_mask);
                self.dispatch_timer_updates(updates, Some(&mut task));
                self.check_cpu_rlimit(&task, None);
                if let Some(status) = task.deliver_signal() {
                    if let Some(exit) = self.exit_task(task, status, true) {
                        return Ok(exit);
                    }
                    break;
                }
                self.flush_parent_notices(Some(&task));
                if task.group_signals.borrow().stopped {
                    runtime::set_task_state(&task, runtime::STOPPED);
                    self.blocked.push((task, Wait::Stopped));
                    break;
                }
                if let Some(mask) = task.restore_mask.take() {
                    task.signal_mask = mask;
                }
                let token = {
                    let mut m = task.memory.borrow_mut();
                    m.refresh_files(task.files.mappings.revision());
                    task.usage.peak_kib = task.usage.peak_kib.max(m.resident_kib());
                    m.token()
                };
                let start = hal::read_time();
                // SAFETY: task 持有根表、用户数据页和共享内核槽位，返回时已恢复内核页表。
                let event = unsafe { hal::enter_user(&mut task.context, token) };
                let trap_time = hal::read_time();
                let elapsed = trap_time.wrapping_sub(start);
                task.usage.user = task.usage.user.saturating_add(elapsed);
                // RR 也会频繁进入系统调用。累计这些用户态片段，避免只记最后一段。
                if task.uses_timeslice() && !matches!(event, UserEvent::Timer) {
                    task.rr_ticks = task.rr_ticks.saturating_sub(elapsed);
                }
                match event {
                    UserEvent::Timer => {
                        self.timer.rearm();
                        self.wake(Some(&mut task));
                        let rank = task.sched_class();
                        if self.ready.has_higher_than(rank) {
                            self.preemptions += 1;
                            task.usage.involuntary += 1;
                            self.ready.push_front(task);
                            break;
                        }
                        if task.uses_timeslice() {
                            task.rr_ticks = task.rr_ticks.saturating_sub(elapsed.max(1));
                            if task.rr_ticks == 0 {
                                task.rr_ticks = self.timer.slice();
                                if self.ready.has_at_or_above(rank) {
                                    self.preemptions += 1;
                                    task.usage.involuntary += 1;
                                    self.ready.push_back(task);
                                    break;
                                }
                            }
                        }
                    }
                    UserEvent::Fault {
                        signal,
                        cause,
                        address,
                        instruction_page_fault,
                        load_page_fault,
                        store_page_fault,
                    } => {
                        if store_page_fault && task.memory.borrow().write_fault(address) {
                            task.usage.minor_faults += 1;
                            continue;
                        }
                        if (instruction_page_fault || load_page_fault || store_page_fault)
                            && task.memory.borrow().anon_fault(
                                address,
                                instruction_page_fault,
                                load_page_fault,
                                store_page_fault,
                            )
                        {
                            task.usage.minor_faults += 1;
                            continue;
                        }
                        let signal = if task.memory.borrow().past_file_end(address) {
                            7
                        } else {
                            signal
                        };

                        if instruction_page_fault
                            && task.memory.borrow_mut().finish_relocation(address)
                        {
                            task.usage.minor_faults += 1;
                            continue;
                        }
                        if (load_page_fault || store_page_fault)
                            && task.memory.borrow_mut().grow_stack(
                                address,
                                task.stack_limit.get()[0],
                                task.creds.euid == 0,
                            )
                        {
                            task.usage.minor_faults += 1;
                            continue;
                        }
                        if task.signal_action(signal as usize).handler > 1
                            && task.signal_mask & signal::bit(signal as usize) == 0
                        {
                            task.queue_thread_signal(signal::Info::fault(signal as usize, address))
                                .expect("standard fault signal");
                            continue;
                        }
                        hal::console_write_fmt(format_args!(
                            "FocOS pid={} fault={} pc={:#x} address={:#x}\n",
                            task.pid,
                            cause,
                            task.context.pc(),
                            address
                        ));
                        if let Some(exit) = self.exit_task(task, signal, true) {
                            return Ok(exit);
                        }
                        break;
                    }
                    UserEvent::Syscall { number, args } => {
                        let (r0, w0) = task.vfs().io_sectors();
                        let result = runtime::with_current_task(&mut task, |task| {
                            self.syscall(task, number, args)
                        });
                        let (r1, w1) = task.vfs().io_sectors();
                        task.usage.input_blocks = task
                            .usage
                            .input_blocks
                            .saturating_add(r1.saturating_sub(r0));
                        task.usage.output_blocks = task
                            .usage
                            .output_blocks
                            .saturating_add(w1.saturating_sub(w0));
                        task.usage.system = task
                            .usage
                            .system
                            .saturating_add(hal::read_time().wrapping_sub(trap_time));
                        let (proc_ns, thread_ns) = self.task_cpu_clocks_ns(&task);
                        let group_mask = self.group_blocked_mask(task.tgid, Some(&task));
                        let updates = task.update_timer(proc_ns, thread_ns, group_mask);
                        self.dispatch_timer_updates(updates, Some(&mut task));
                        self.check_cpu_rlimit(&task, None);
                        if self.trace {
                            match &result {
                                Err(e) => hal::console_write_fmt(format_args!(
                                    "pid={} sys={} a0={:#x} err={}\n",
                                    task.pid, number, args[0], e
                                )),
                                Ok(Action::Return(n)) => hal::console_write_fmt(format_args!(
                                    "pid={} sys={} -> {:#x}\n",
                                    task.pid, number, n
                                )),
                                _ => {}
                            }
                        }
                        match result {
                            Err(e) => task.finish(-e),
                            Ok(Action::Return(value)) => task.finish(value as isize),
                            Ok(Action::Restored) => {}
                            Ok(Action::Exec) => {
                                self.release_vfork(task.pid);
                            }
                            Ok(Action::Yield) => {
                                task.finish(0);
                                task.rr_ticks = self.timer.slice();
                                self.wake(Some(&mut task));
                                task.usage.voluntary +=
                                    u64::from(self.ready.has_at_or_above(task.sched_class()));
                                self.ready.push_back(task);
                                break;
                            }
                            Ok(Action::Block(wait)) => {
                                task.usage.voluntary += 1;
                                if let Wait::Vfork(pid) = wait {
                                    task.finish(pid as isize);
                                }
                                runtime::set_task_state(&task, runtime::SLEEPING);
                                self.blocked.push((task, wait));
                                while self.wake(None) {}
                                break;
                            }
                            Ok(action @ (Action::Exit(_) | Action::ExitThread(_))) => {
                                let (status, whole) = match action {
                                    Action::Exit(status) => (status, true),
                                    Action::ExitThread(status) => (status, false),
                                    _ => unreachable!(),
                                };
                                if let Some(exit) = self.exit_task(task, status, whole) {
                                    return Ok(exit);
                                }
                                break;
                            }
                        }
                        while self.wake(Some(&mut task)) {}
                        if self.ready.has_higher_than(task.sched_class()) {
                            self.preemptions += 1;
                            task.usage.involuntary += 1;
                            self.ready.push_front(task);
                            break;
                        }
                    }
                }
            }
        }
    }
}

struct Program {
    memory: Memory,
    context: UserContext,
    exe_path: String,
    comm: [u8; 16],
    creds: Creds,
    dumpable: u8,
}

fn executable_comm(path: &str) -> [u8; 16] {
    let mut comm = [0; 16];
    let name = path.rsplit('/').next().unwrap_or(path).as_bytes();
    let len = name.len().min(comm.len() - 1);
    comm[..len].copy_from_slice(&name[..len]);
    comm
}

fn load_program(
    fs: &BootVolume,
    (mut executable_fs, mut base, path): (&BootVolume, PathBase<'_>, &str),
    mut argv: Vec<Vec<u8>>,
    env: &[Vec<u8>],
    stack_limit: usize,
    (caller_creds, no_new_privs): (&Creds, bool),
) -> Result<Program> {
    let comm = executable_comm(path);
    let mut name = path.to_string();
    for _ in 0..4 {
        let file = executable_fs.executable_at(base, &name, caller_creds)?;
        let mut prefix = [0u8; 256];
        let len = file.info.size.min(prefix.len() as u64) as usize;
        let bytes = &mut prefix[..len];
        file.read_exact_at(0, bytes)?;
        if !bytes.starts_with(b"#!") {
            let (creds, dumpable) =
                caller_creds.exec_transition(&file.info, no_new_privs, file.is_nosuid());
            let (memory, context) = Memory::load(
                fs,
                &name,
                &file,
                &argv,
                env,
                stack_limit,
                (caller_creds, &creds),
            )?;
            return Ok(Program {
                memory,
                context,
                exe_path: file.path_hint().to_string(),
                comm,
                creds,
                dumpable,
            });
        }
        caller_creds
            .fs_creds()
            .check_access(&file.info, MAY_READ)
            .map_err(FsError::to_errno)?;
        let end = bytes
            .iter()
            .position(|b| *b == b'\n')
            .or_else(|| (file.info.size <= 256).then_some(len))
            .ok_or(ENOEXEC)?;
        let line = bytes[2..end].trim_ascii();
        let split = line
            .iter()
            .position(u8::is_ascii_whitespace)
            .unwrap_or(line.len());
        let interp = core::str::from_utf8(&line[..split]).map_err(|_| ENOEXEC)?;
        let option = line[split..].trim_ascii();
        if !interp.starts_with('/') {
            return Err(ENOEXEC);
        }
        let mut args = vec![interp.as_bytes().to_vec()];
        if !option.is_empty() {
            args.push(option.to_vec());
        }
        args.push(name.into_bytes());
        args.extend(argv.into_iter().skip(1));
        name = interp.to_string();
        base = PathBase::Root;
        executable_fs = fs;
        argv = args;
    }
    Err(40)
}

/// 在启动文件源上运行真正的 PID 1，返回 Linux wait 状态。所有任务退出后回收其页。
///
/// # Safety
/// 仅限单 hart，调用前必须安装异常向量、初始化内核页表、关闭本核中断并独占时钟。
pub unsafe fn run(
    vfs: Vfs,
    program: &str,
    argv: Vec<String>,
    cwd: &str,
    frequency: u64,
    trace: bool,
) -> Result<i32> {
    let before = mm::available_frames();
    let env = vec![
        format!("PATH={cwd}:/bin:/usr/bin").into_bytes(),
        format!("PWD={cwd}").into_bytes(),
        b"HOME=/".to_vec(),
    ];
    let volume = BootVolume::new(vfs);
    let mount_ns = volume.vfs.namespace().clone();
    let Program {
        mut memory,
        context,
        exe_path,
        comm,
        creds,
        dumpable,
    } = load_program(
        &volume,
        (&volume, PathBase::Root, program),
        argv.into_iter().map(String::into_bytes).collect(),
        &env,
        memory::STACK_CAPACITY,
        (&Creds::default(), false),
    )?;
    let init_stack_limit = Rc::new(Cell::new([memory::STACK_CAPACITY; 2]));
    memory.set_stack_limit(init_stack_limit.clone());
    let mut limits = [[usize::MAX; 2]; 16];
    limits[abi::RLIMIT_STACK] = [memory::STACK_CAPACITY; 2];
    limits[abi::RLIMIT_NOFILE] = [fd::FD_LIMIT; 2];
    limits[abi::RLIMIT_RTPRIO] = [0; 2];
    let init_rlimits = Rc::new(RefCell::new(limits));
    memory.set_rlimits(init_rlimits.clone());
    memory.set_privileged(creds.euid == 0);
    let files = volume.files.clone();
    let fds = Fds::stdio(&volume)?;
    let cwd = volume.open(cwd, OpenFlags::DIRECTORY, 0)?;
    drop(volume);
    runtime::clear_tgids();
    let mut sched = Scheduler {
        timer: Timer::start(frequency),
        ready: RunQueue::new(),
        blocked: Vec::new(),
        zombies: Vec::new(),
        next_pid: 2,
        preemptions: 0,
        trace,
        sysv: sysv_ipc::SysvIpcTable::default(),
    };
    let init = Task {
        pid: 1,
        tgid: 1,
        parent: 0,
        group: 1,
        creds,
        did_exec: true,
        exit_signal: SIGCHLD,
        files: files.clone(),
        mount_ns,
        context,
        memory: Rc::new(RefCell::new(memory)),
        fds,
        fs_context: Rc::new(RefCell::new(FsContext { cwd, umask: 0o022 })),
        dead_threads: Rc::default(),
        stack_limit: init_stack_limit,
        rlimits: init_rlimits,
        robust_list: 0,
        clear_tid: 0,
        signal_mask: 0,
        signal_actions: Rc::default(),
        group_signals: Rc::default(),
        pending: signal::Signals::default(),
        claimed: None,
        restore_mask: None,
        altstack: [0, 2, 0],
        sched_policy: SCHED_NORMAL,
        sched_priority: 0,
        sched_deadline_params: [0; 3],
        sched_reset_on_fork: false,
        rr_ticks: sched.timer.slice(),
        comm,
        exe_path,
        pdeathsig: 0,
        dumpable,
        no_new_privs: false,
        sem_undo_id: Rc::new(1),
        usage: Usage::default(),
        children_usage: Usage::default(),
    };
    runtime::register_task(&init);
    sched.ready.push_back(init);
    let result = sched.run();
    sched.timer.stop();
    let reaped_bg = sched.ready.len() + sched.blocked.len();
    let ready = core::iter::from_fn(|| sched.ready.pop_front());
    for task in ready.chain(sched.blocked.drain(..).map(|(task, _)| task)) {
        if Rc::strong_count(&task.memory) == 1 {
            task.files
                .shm
                .detach_all(&mut task.memory.borrow_mut(), task.tgid);
        }
    }
    sched.zombies.clear();
    if reaped_bg > 0 {
        hal::console_write_fmt(format_args!(
            "FocOS cleanup: reaped {reaped_bg} background tasks\n"
        ));
    }
    hal::console_write_fmt(format_args!(
        "FocOS tasks: preemptions={}\n",
        sched.preemptions
    ));
    drop(sched);
    runtime::clear_tgids();
    let reap_result = files.mappings.reap();
    files.shm.clear_all();
    files.locks.clear_all();
    if let Err(errno) = reap_result {
        hal::console_write_fmt(format_args!(
            "FocOS cleanup: file mapping reap failed errno={errno}\n"
        ));
    }
    let after = mm::available_frames();
    if before != after {
        hal::console_write_fmt(format_args!(
            "FocOS cleanup: frame leak before={before} after={after}\n"
        ));
    }
    if before != after || reap_result.is_err() {
        return Err(FsError::Busy.to_errno());
    }
    result
}
