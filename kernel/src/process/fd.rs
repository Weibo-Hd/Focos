//! fork/dup 共享打开文件描述，最后一个管道端关闭后唤醒读写者。
use super::{BootVolume, error::*};
use crate::fs::{
    FdTable, FsCreds, FsError, Metadata, NodeKind, OpenFileDescription, OpenFlags, PathBase,
    SeekFrom,
};
use alloc::{
    collections::{BTreeMap, VecDeque},
    rc::{Rc, Weak},
    sync::Arc,
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU64, Ordering};

const APPEND: usize = 0x400;
const EFD_SEMAPHORE: usize = 1;
const EPOLL_CTL_ADD: usize = 1;
const EPOLL_CTL_DEL: usize = 2;
const EPOLL_CTL_MOD: usize = 3;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;
const EPOLL_MAX_NESTS: usize = 5;
const EPOLL_MAX_DEPTH: usize = 8;
static NEXT_PIPE: AtomicU64 = AtomicU64::new(1);

pub const CLOEXEC: usize = 0x80000;
pub const NONBLOCK: usize = 0x800;
pub(super) const O_PATH: usize = 0x200000;
pub(super) const FD_LIMIT: usize = 1024;
pub const PIPE_BUF: usize = 4096;
pub const PIPE_MAX_SZ: usize = 1024 * 1024;

struct Pipe {
    ino: u64,
    bytes: VecDeque<u8>,
    capacity: usize,
    readers: usize,
    writers: usize,
    read_gen: u64,
    write_gen: u64,
    hup_err_gen: u64,
}

struct EventFd {
    ino: u64,
    count: u64,
    semaphore: bool,
    read_gen: u64,
    write_gen: u64,
}

pub(super) struct TimerFd {
    ino: u64,
    clockid: usize,
    deadline_ns: Option<u64>,
    interval_ns: u64,
    expirations: u64,
    read_gen: u64,
}

impl TimerFd {
    fn now_ns(&self) -> u64 {
        if self.clockid == 0 {
            super::runtime::realtime_ns().unwrap_or_else(super::runtime::monotonic_ns)
        } else {
            super::runtime::monotonic_ns()
        }
    }

    fn refresh(&mut self) {
        let Some(dl) = self.deadline_ns else {
            return;
        };
        let now = self.now_ns();
        if now < dl {
            return;
        }
        let was_zero = self.expirations == 0;
        if let Some(q) = (now - dl).checked_div(self.interval_ns) {
            let ticks = q + 1;
            self.expirations = self.expirations.saturating_add(ticks);
            self.deadline_ns = Some(dl.saturating_add(ticks.saturating_mul(self.interval_ns)));
        } else {
            self.expirations = self.expirations.saturating_add(1);
            self.deadline_ns = None;
        }
        // 仅在由未到期（expirations == 0）首次变为可读时推进 read_gen，避免未读周期 timerfd 反复触发 EPOLLET。
        if was_zero && self.expirations > 0 {
            self.read_gen = self.read_gen.wrapping_add(1);
        }
    }

    pub fn settime(&mut self, abstime: bool, value_ns: u64, interval_ns: u64) -> (u64, u64) {
        let old = self.gettime();
        self.expirations = 0;
        self.interval_ns = interval_ns;
        if value_ns == 0 {
            self.deadline_ns = None;
        } else {
            let dl = if abstime {
                value_ns
            } else {
                self.now_ns().saturating_add(value_ns)
            };
            self.deadline_ns = Some(dl);
        }
        old
    }

    pub fn gettime(&mut self) -> (u64, u64) {
        self.refresh();
        let rem = self
            .deadline_ns
            .map_or(0, |dl| dl.saturating_sub(self.now_ns()));
        (rem, self.interval_ns)
    }

    fn deadline_ticks(&mut self) -> Option<u64> {
        self.refresh();
        if self.expirations > 0 {
            return Some(crate::hal::read_time());
        }
        self.next_future_deadline_ticks_refreshed()
    }

    /// 返回下一次未来到期时刻（用于已消费边沿的 `EPOLLET` 监听；已可读时不再唤醒）。
    fn next_future_deadline_ticks(&mut self) -> Option<u64> {
        self.refresh();
        if self.expirations > 0 {
            return None;
        }
        self.next_future_deadline_ticks_refreshed()
    }

    fn next_future_deadline_ticks_refreshed(&self) -> Option<u64> {
        let dl = self.deadline_ns?;
        let now_ticks = crate::hal::read_time();
        let rem_ns = dl.saturating_sub(self.now_ns());
        let freq = super::runtime::timer_freq();
        let rem_ticks = (u128::from(rem_ns) * u128::from(freq)).div_ceil(1_000_000_000);
        Some(now_ticks.saturating_add(u64::try_from(rem_ticks).unwrap_or(u64::MAX)))
    }
}

struct EpollEntry {
    target: Weak<OpenFile>,
    events: u32,
    data: u64,
    last_ready: i16,
    last_read_gen: u64,
    last_write_gen: u64,
    base_read_gen: u64,
    base_write_gen: u64,
    base_hup_err_gen: u64,
    last_contrib: Cell<u64>,
    disabled: bool,
}

impl EpollEntry {
    fn gen_contribution(
        events: u32,
        read_gen: u64,
        write_gen: u64,
        hup_err_gen: u64,
        base_read_gen: u64,
        base_write_gen: u64,
        base_hup_err_gen: u64,
    ) -> u64 {
        use super::poll::{IN, OUT, RDNORM, WRNORM};
        let mut acc = hup_err_gen
            .wrapping_sub(base_hup_err_gen)
            .rotate_left(31)
            .wrapping_mul(0x517c_c1b7_2722_0a95);
        if (events as i16) & (IN | RDNORM) != 0 {
            acc = acc.wrapping_add(
                read_gen
                    .wrapping_sub(base_read_gen)
                    .wrapping_mul(0xbf58_476d_1ce4_e5b9),
            );
        }
        if (events as i16) & (OUT | WRNORM) != 0 {
            acc = acc.wrapping_add(
                write_gen
                    .wrapping_sub(base_write_gen)
                    .rotate_left(17)
                    .wrapping_mul(0x94d0_49bb_1331_11eb),
            );
        }
        acc
    }

    fn et_deliver(&self, ready: i16, read_gen: u64, write_gen: u64) -> i16 {
        use super::poll::{ERR, HUP, IN, OUT, RDNORM, WRNORM};
        let read_mask = IN | RDNORM;
        let write_mask = OUT | WRNORM;
        let mut edge = ready & !self.last_ready;
        if (ready & read_mask) != 0 && read_gen != self.last_read_gen {
            edge |= ready & read_mask;
        }
        if (ready & write_mask) != 0 && write_gen != self.last_write_gen {
            edge |= ready & write_mask;
        }
        if (ready & (HUP | ERR)) != 0
            && (read_gen != self.last_read_gen || write_gen != self.last_write_gen)
        {
            edge |= ready & (HUP | ERR);
        }
        edge
    }
}

pub(super) struct Epoll {
    ino: u64,
    entries: BTreeMap<(usize, usize), EpollEntry>,
    parents: Vec<Weak<OpenFile>>,
    cursor: usize,
    notify_gen: u64,
    retired_gen: u64,
}

impl Epoll {
    fn contains_epoll(&self, needle: *const OpenFile, depth: usize) -> bool {
        if depth >= EPOLL_MAX_DEPTH {
            return true;
        }
        for entry in self.entries.values() {
            let Some(f) = entry.target.upgrade() else {
                continue;
            };
            if core::ptr::eq(Rc::as_ptr(&f), needle) {
                return true;
            }
            if let Kind::Epoll(sub) = &f.kind
                && sub.borrow().contains_epoll(needle, depth + 1)
            {
                return true;
            }
        }
        false
    }

    fn max_descendant_depth(&self, depth: usize) -> usize {
        if depth >= EPOLL_MAX_DEPTH {
            return 0;
        }
        let mut best = 0usize;
        for entry in self.entries.values() {
            let Some(f) = entry.target.upgrade() else {
                continue;
            };
            if let Kind::Epoll(sub) = &f.kind {
                best = best.max(1 + sub.borrow().max_descendant_depth(depth + 1));
            }
        }
        best
    }

    fn max_ancestor_depth(&self, depth: usize) -> usize {
        if depth >= EPOLL_MAX_DEPTH {
            return 0;
        }
        let mut best = 0usize;
        for parent in &self.parents {
            let Some(f) = parent.upgrade() else {
                continue;
            };
            if let Kind::Epoll(sup) = &f.kind {
                best = best.max(1 + sup.borrow().max_ancestor_depth(depth + 1));
            }
        }
        best
    }

    fn prune_dead_entries(&mut self) {
        self.entries.retain(|_, e| {
            if e.target.strong_count() > 0 {
                true
            } else {
                if !e.disabled {
                    self.retired_gen = self.retired_gen.wrapping_add(e.last_contrib.get());
                }
                false
            }
        });
    }

    pub fn ctl(
        &mut self,
        self_file: &Rc<OpenFile>,
        op: usize,
        fd: usize,
        target: &Rc<OpenFile>,
        events: u32,
        data: u64,
    ) -> Result<()> {
        if Rc::ptr_eq(self_file, target) {
            return Err(EINVAL);
        }
        if !target.is_epoll_supported() {
            return Err(EPERM);
        }
        self.prune_dead_entries();
        self.parents.retain(|p| p.strong_count() > 0);
        let key = (Rc::as_ptr(target) as usize, fd);
        match op {
            EPOLL_CTL_ADD => {
                if self.entries.contains_key(&key) {
                    return Err(EEXIST);
                }
                if let Kind::Epoll(sub) = &target.kind {
                    let sub_ref = sub.borrow();
                    if sub_ref.contains_epoll(Rc::as_ptr(self_file), 0) {
                        return Err(ELOOP);
                    }
                    let total_nodes =
                        self.max_ancestor_depth(0) + 2 + sub_ref.max_descendant_depth(0);
                    if total_nodes > EPOLL_MAX_NESTS {
                        return Err(EINVAL);
                    }
                    drop(sub_ref);
                    sub.borrow_mut().parents.push(Rc::downgrade(self_file));
                }
                let (base_read_gen, base_write_gen) = target.epoll_event_gens_depth(1);
                let base_hup_err_gen = target.epoll_hup_err_gen();
                self.entries.insert(
                    key,
                    EpollEntry {
                        target: Rc::downgrade(target),
                        events,
                        data,
                        last_ready: 0,
                        last_read_gen: u64::MAX,
                        last_write_gen: u64::MAX,
                        base_read_gen,
                        base_write_gen,
                        base_hup_err_gen,
                        last_contrib: Cell::new(0),
                        disabled: false,
                    },
                );
                if target.poll_events_depth((events & 0x7fff) as i16, 1) != 0 {
                    self.notify_gen = self.notify_gen.wrapping_add(1);
                }
                Ok(())
            }
            EPOLL_CTL_DEL => {
                let entry = self.entries.remove(&key).ok_or(ENOENT)?;
                if !entry.disabled {
                    let (rg, wg) = target.epoll_event_gens_depth(1);
                    let hg = target.epoll_hup_err_gen();
                    self.retired_gen = self.retired_gen.wrapping_add(EpollEntry::gen_contribution(
                        entry.events,
                        rg,
                        wg,
                        hg,
                        entry.base_read_gen,
                        entry.base_write_gen,
                        entry.base_hup_err_gen,
                    ));
                }
                if let Kind::Epoll(sub) = &target.kind {
                    let self_ptr = Rc::as_ptr(self_file);
                    let pos = sub.borrow().parents.iter().position(|p| {
                        p.upgrade()
                            .is_some_and(|f| core::ptr::eq(Rc::as_ptr(&f), self_ptr))
                    });
                    if let Some(idx) = pos {
                        sub.borrow_mut().parents.swap_remove(idx);
                    }
                }
                Ok(())
            }
            EPOLL_CTL_MOD => {
                let entry = self.entries.get_mut(&key).ok_or(ENOENT)?;
                let (rg, wg) = target.epoll_event_gens_depth(1);
                let hg = target.epoll_hup_err_gen();
                if !entry.disabled {
                    self.retired_gen = self.retired_gen.wrapping_add(EpollEntry::gen_contribution(
                        entry.events,
                        rg,
                        wg,
                        hg,
                        entry.base_read_gen,
                        entry.base_write_gen,
                        entry.base_hup_err_gen,
                    ));
                }
                entry.events = events;
                entry.data = data;
                entry.last_ready = 0;
                entry.last_read_gen = u64::MAX;
                entry.last_write_gen = u64::MAX;
                entry.base_read_gen = rg;
                entry.base_write_gen = wg;
                entry.base_hup_err_gen = hg;
                entry.last_contrib.set(0);
                entry.disabled = false;
                if target.poll_events_depth((events & 0x7fff) as i16, 1) != 0 {
                    self.notify_gen = self.notify_gen.wrapping_add(1);
                }
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    pub fn collect_checked(
        &mut self,
        maxevents: usize,
        depth: usize,
        check_writable: impl FnOnce(usize) -> Result<()>,
    ) -> Result<Vec<super::abi::EpollEvent>> {
        let mut out = Vec::new();
        if depth >= EPOLL_MAX_DEPTH || maxevents == 0 {
            return Ok(out);
        }
        self.prune_dead_entries();
        let total = self.entries.len();
        if total == 0 {
            self.cursor = 0;
            return Ok(out);
        }
        let start = self.cursor % total;
        let keys: Vec<(usize, usize)> = self.entries.keys().copied().collect();
        let mut updates = Vec::new();
        let mut scanned = 0usize;
        for step in 0..total {
            let idx = (start + step) % total;
            scanned = step + 1;
            let key = keys[idx];
            let Some(entry) = self.entries.get(&key) else {
                continue;
            };
            if entry.disabled {
                continue;
            }
            let Some(target) = entry.target.upgrade() else {
                continue;
            };
            let req = (entry.events & 0x7fff) as i16;
            let ready = target.poll_events_depth(req, depth + 1);
            let (read_gen, write_gen) = target.epoll_event_gens_depth(depth + 1);
            let hup_err_gen = target.epoll_hup_err_gen();
            let deliver = if entry.events & EPOLLET != 0 {
                entry.et_deliver(ready, read_gen, write_gen)
            } else {
                ready
            };
            let disable = deliver != 0 && entry.events & EPOLLONESHOT != 0;
            updates.push((key, ready, read_gen, write_gen, hup_err_gen, disable));
            if deliver != 0 {
                // EPOLLET 用边沿决定是否投递，一旦投递须写出完整的当前就绪掩码 ready。
                out.push(super::abi::EpollEvent::new(ready as u16 as u32, entry.data));
                if out.len() >= maxevents {
                    break;
                }
            }
        }
        if !out.is_empty() {
            check_writable(out.len())?;
        }
        for (key, ready, read_gen, write_gen, hup_err_gen, disable) in updates {
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.last_ready = ready;
                entry.last_read_gen = read_gen;
                entry.last_write_gen = write_gen;
                if disable && !entry.disabled {
                    self.retired_gen = self.retired_gen.wrapping_add(EpollEntry::gen_contribution(
                        entry.events,
                        read_gen,
                        write_gen,
                        hup_err_gen,
                        entry.base_read_gen,
                        entry.base_write_gen,
                        entry.base_hup_err_gen,
                    ));
                    entry.last_contrib.set(0);
                    entry.disabled = true;
                }
            }
        }
        self.cursor = (start + scanned) % total;
        Ok(out)
    }

    pub fn has_ready(&self, depth: usize) -> bool {
        if depth >= EPOLL_MAX_DEPTH {
            return false;
        }
        for entry in self.entries.values() {
            if entry.disabled {
                continue;
            }
            let Some(target) = entry.target.upgrade() else {
                continue;
            };
            let req = (entry.events & 0x7fff) as i16;
            let ready = target.poll_events_depth(req, depth + 1);
            if entry.events & EPOLLET != 0 {
                let (read_gen, write_gen) = target.epoll_event_gens_depth(depth + 1);
                if entry.et_deliver(ready, read_gen, write_gen) != 0 {
                    return true;
                }
            } else if ready != 0 {
                return true;
            }
        }
        false
    }

    fn entry_et_consumed(entry: &EpollEntry, target: &OpenFile, depth: usize) -> bool {
        if entry.events & EPOLLET == 0 {
            return false;
        }
        let req = (entry.events & 0x7fff) as i16;
        let ready = target.poll_events_depth(req, depth + 1);
        let (read_gen, write_gen) = target.epoll_event_gens_depth(depth + 1);
        ready != 0 && entry.et_deliver(ready, read_gen, write_gen) == 0
    }

    pub fn external_wakeup(&self, depth: usize, ancestor_et_consumed: bool) -> bool {
        use super::poll::{IN, RDNORM};
        if depth >= EPOLL_MAX_DEPTH {
            return false;
        }
        self.entries.values().any(|entry| {
            if entry.disabled || (entry.events as i16) & (IN | RDNORM) == 0 {
                return false;
            }
            let Some(target) = entry.target.upgrade() else {
                return false;
            };
            let et_consumed =
                ancestor_et_consumed || Self::entry_et_consumed(entry, &target, depth);
            match &target.kind {
                Kind::TimerFd(tf) if et_consumed => {
                    tf.borrow_mut().next_future_deadline_ticks().is_some()
                }
                Kind::Epoll(sub) => sub.borrow().external_wakeup(depth + 1, et_consumed),
                _ => target.has_external_wakeup_depth(depth + 1),
            }
        })
    }

    pub fn next_deadline_ticks(&self, depth: usize, ancestor_et_consumed: bool) -> Option<u64> {
        use super::poll::{IN, RDNORM};
        if depth >= EPOLL_MAX_DEPTH {
            return None;
        }
        self.entries
            .values()
            .filter(|e| !e.disabled && (e.events as i16) & (IN | RDNORM) != 0)
            .filter_map(|e| {
                let target = e.target.upgrade()?;
                let et_consumed =
                    ancestor_et_consumed || Self::entry_et_consumed(e, &target, depth);
                match &target.kind {
                    Kind::TimerFd(tf) => {
                        if et_consumed {
                            tf.borrow_mut().next_future_deadline_ticks()
                        } else {
                            tf.borrow_mut().deadline_ticks()
                        }
                    }
                    Kind::Epoll(sub) => sub.borrow().next_deadline_ticks(depth + 1, et_consumed),
                    _ => None,
                }
            })
            .min()
    }

    fn aggregate_event_gens(&self, depth: usize) -> (u64, u64) {
        if depth >= EPOLL_MAX_DEPTH {
            return (0, 0);
        }
        // 内层 epoll 对外层恒表现为可读（EPOLLIN）：融合自身 ctl 代数、已退役增量与活跃条目关注方向的增量。
        let mut combined = self
            .notify_gen
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(self.retired_gen);
        for entry in self.entries.values() {
            if entry.disabled {
                continue;
            }
            let contrib = if let Some(target) = entry.target.upgrade() {
                let (rg, wg) = target.epoll_event_gens_depth(depth + 1);
                let hg = target.epoll_hup_err_gen();
                let c = EpollEntry::gen_contribution(
                    entry.events,
                    rg,
                    wg,
                    hg,
                    entry.base_read_gen,
                    entry.base_write_gen,
                    entry.base_hup_err_gen,
                );
                entry.last_contrib.set(c);
                c
            } else {
                entry.last_contrib.get()
            };
            combined = combined.wrapping_add(contrib);
        }
        (combined, 0)
    }
}

#[derive(Clone)]
enum NonVfsObj {
    ReadPipe(Rc<RefCell<Pipe>>),
    WritePipe(Rc<RefCell<Pipe>>),
    SocketPair(Rc<RefCell<Pipe>>),
    EventFd {
        inner: Rc<RefCell<EventFd>>,
        read: bool,
        write: bool,
    },
    TimerFd(Rc<RefCell<TimerFd>>),
    Epoll(Rc<RefCell<Epoll>>),
}

enum Kind {
    Node(Arc<OpenFileDescription>),
    PathOnly(Arc<OpenFileDescription>),
    NonVfsPath(NonVfsObj),
    ReadPipe(Rc<RefCell<Pipe>>),
    WritePipe(Rc<RefCell<Pipe>>),
    SocketPair {
        rx: Rc<RefCell<Pipe>>,
        tx: Rc<RefCell<Pipe>>,
    },
    EventFd(Rc<RefCell<EventFd>>),
    TimerFd(Rc<RefCell<TimerFd>>),
    Epoll(Rc<RefCell<Epoll>>),
    /// 多个 FD 可以指向同一个连接（dup、fork、accept），最后一个引用关闭时才拆栈。
    Socket(Rc<crate::net::Socket>),
}

pub struct OpenFile {
    kind: Kind,
    mode: u16,
    flags: Cell<usize>,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        match &self.kind {
            Kind::ReadPipe(p) => {
                let mut p = p.borrow_mut();
                p.readers = p.readers.saturating_sub(1);
                if p.readers == 0 {
                    p.write_gen = p.write_gen.wrapping_add(1);
                    p.hup_err_gen = p.hup_err_gen.wrapping_add(1);
                }
            }
            Kind::WritePipe(p) => {
                let mut p = p.borrow_mut();
                p.writers = p.writers.saturating_sub(1);
                if p.writers == 0 {
                    p.read_gen = p.read_gen.wrapping_add(1);
                    p.hup_err_gen = p.hup_err_gen.wrapping_add(1);
                }
            }
            Kind::SocketPair { rx, tx } => {
                {
                    let mut r = rx.borrow_mut();
                    r.readers = r.readers.saturating_sub(1);
                    if r.readers == 0 {
                        r.write_gen = r.write_gen.wrapping_add(1);
                        r.hup_err_gen = r.hup_err_gen.wrapping_add(1);
                    }
                }
                {
                    let mut t = tx.borrow_mut();
                    t.writers = t.writers.saturating_sub(1);
                    if t.writers == 0 {
                        t.read_gen = t.read_gen.wrapping_add(1);
                        t.hup_err_gen = t.hup_err_gen.wrapping_add(1);
                    }
                }
            }
            _ => {}
        }
    }
}

impl OpenFile {
    pub fn can_read(&self) -> bool {
        match &self.kind {
            Kind::Node(f) => f.readable(),
            Kind::ReadPipe(_) | Kind::SocketPair { .. } | Kind::TimerFd(_) | Kind::Socket(_) => {
                true
            }
            Kind::EventFd(_) => matches!(self.flags() & 3, 0 | 2),
            Kind::WritePipe(_) | Kind::PathOnly(_) | Kind::NonVfsPath(_) | Kind::Epoll(_) => false,
        }
    }
    pub fn can_write(&self) -> bool {
        match &self.kind {
            Kind::Node(f) => f.writable(),
            Kind::WritePipe(_) | Kind::SocketPair { .. } | Kind::Socket(_) => true,
            Kind::EventFd(_) => matches!(self.flags() & 3, 1 | 2),
            Kind::ReadPipe(_)
            | Kind::PathOnly(_)
            | Kind::NonVfsPath(_)
            | Kind::TimerFd(_)
            | Kind::Epoll(_) => false,
        }
    }
    pub fn is_path_only(&self) -> bool {
        matches!(self.kind, Kind::PathOnly(_) | Kind::NonVfsPath(_))
    }
    pub fn is_socket(&self) -> bool {
        matches!(&self.kind, Kind::Socket(_))
    }
    /// 阻塞 connect 的唤醒判定：握手已经有结论（成功或失败）。
    pub fn connect_settled(&self) -> bool {
        match &self.kind {
            Kind::Socket(socket) => socket.connect_settled(),
            _ => false,
        }
    }
    pub fn socket(&self) -> Result<&Rc<crate::net::Socket>> {
        match &self.kind {
            Kind::Socket(socket) => Ok(socket),
            _ => Err(ENOTSOCK),
        }
    }
    /// 返回经 `/proc/<pid>/fd/<n>` 跟随该对象时的有效读/写能力（供 `openat` 重开与 `faccessat` 共用）。
    pub fn proc_access_caps(&self) -> (bool, bool) {
        match &self.kind {
            Kind::ReadPipe(_) | Kind::NonVfsPath(NonVfsObj::ReadPipe(_)) => (true, false),
            Kind::WritePipe(_) | Kind::NonVfsPath(NonVfsObj::WritePipe(_)) => (false, true),
            Kind::SocketPair { .. } | Kind::NonVfsPath(NonVfsObj::SocketPair(_)) => (true, true),
            Kind::EventFd(_) => (self.can_read(), self.can_write()),
            Kind::NonVfsPath(NonVfsObj::EventFd { read, write, .. }) => (*read, *write),
            Kind::TimerFd(_) | Kind::NonVfsPath(NonVfsObj::TimerFd(_)) => (true, false),
            Kind::Epoll(_) | Kind::NonVfsPath(NonVfsObj::Epoll(_)) => (false, false),
            Kind::Node(_) | Kind::PathOnly(_) | Kind::Socket(_) => {
                (self.can_read(), self.can_write())
            }
        }
    }
    pub fn reopen_proc_fd(&self, flags: usize) -> Result<Rc<Self>> {
        const CREAT: usize = 0x40;
        const EXCL: usize = 0x80;
        const TRUNC: usize = 0x200;
        const DIRECTORY: usize = 0x10000;
        const NOFOLLOW: usize = 0x20000;
        const LARGEFILE: usize = 0x8000;
        const NOCTTY: usize = 0x100;
        if flags
            & !(3
                | CREAT
                | EXCL
                | TRUNC
                | APPEND
                | DIRECTORY
                | NOFOLLOW
                | CLOEXEC
                | NONBLOCK
                | LARGEFILE
                | NOCTTY
                | O_PATH)
            != 0
        {
            return Err(EOPNOTSUPP);
        }
        if flags & DIRECTORY != 0 {
            return Err(ENOTDIR);
        }
        let obj = match &self.kind {
            // socket 不能经 /proc/<pid>/fd 重开。
            Kind::Socket(_) => return Err(EOPNOTSUPP),
            Kind::ReadPipe(p) => NonVfsObj::ReadPipe(p.clone()),
            Kind::WritePipe(p) => NonVfsObj::WritePipe(p.clone()),
            Kind::SocketPair { rx, .. } => NonVfsObj::SocketPair(rx.clone()),
            Kind::EventFd(e) => NonVfsObj::EventFd {
                inner: e.clone(),
                read: self.can_read(),
                write: self.can_write(),
            },
            Kind::TimerFd(t) => NonVfsObj::TimerFd(t.clone()),
            Kind::Epoll(e) => NonVfsObj::Epoll(e.clone()),
            Kind::NonVfsPath(o) => o.clone(),
            Kind::Node(_) | Kind::PathOnly(_) => return Err(ENOENT),
        };
        if flags & O_PATH != 0 {
            let keep = flags & (O_PATH | DIRECTORY | NOFOLLOW);
            return Ok(Self::new(Kind::NonVfsPath(obj), self.mode, keep));
        }
        let acc = flags & 3;
        if acc == 3 {
            return Err(EINVAL);
        }
        let keep = flags & !(CREAT | EXCL | TRUNC | CLOEXEC | NOCTTY);
        match obj {
            NonVfsObj::SocketPair(_) => Err(ENXIO),
            NonVfsObj::ReadPipe(p) => {
                if acc != 0 {
                    return Err(EACCES);
                }
                {
                    let mut pipe = p.borrow_mut();
                    if pipe.readers == 0 {
                        pipe.write_gen = pipe.write_gen.wrapping_add(1);
                        pipe.hup_err_gen = pipe.hup_err_gen.wrapping_add(1);
                    }
                    pipe.readers += 1;
                }
                Ok(Self::new(Kind::ReadPipe(p), self.mode, keep))
            }
            NonVfsObj::WritePipe(p) => {
                if acc != 1 {
                    return Err(EACCES);
                }
                {
                    let mut pipe = p.borrow_mut();
                    if pipe.writers == 0 {
                        pipe.read_gen = pipe.read_gen.wrapping_add(1);
                        pipe.hup_err_gen = pipe.hup_err_gen.wrapping_add(1);
                    }
                    pipe.writers += 1;
                }
                Ok(Self::new(Kind::WritePipe(p), self.mode, keep))
            }
            NonVfsObj::EventFd { .. } | NonVfsObj::TimerFd(_) | NonVfsObj::Epoll(_) => Err(EACCES),
        }
    }
    pub fn is_eventfd(&self) -> bool {
        matches!(self.kind, Kind::EventFd(_))
    }
    pub fn is_timerfd(&self) -> bool {
        matches!(self.kind, Kind::TimerFd(_))
    }
    pub fn is_anon_fd(&self) -> bool {
        matches!(
            self.kind,
            Kind::EventFd(_) | Kind::TimerFd(_) | Kind::Epoll(_)
        )
    }
    pub fn is_epoll_supported(&self) -> bool {
        match &self.kind {
            Kind::Node(f) => !matches!(
                f.kind(),
                NodeKind::RegularFile
                    | NodeKind::Directory
                    | NodeKind::BlockDevice
                    | NodeKind::Symlink
            ),
            Kind::PathOnly(_) | Kind::NonVfsPath(_) => false,
            Kind::ReadPipe(_)
            | Kind::WritePipe(_)
            | Kind::SocketPair { .. }
            | Kind::EventFd(_)
            | Kind::TimerFd(_)
            | Kind::Epoll(_)
            | Kind::Socket(_) => true,
        }
    }
    pub fn check_io_request(&self, write: bool, len: usize) -> Result<()> {
        match &self.kind {
            Kind::EventFd(_) => {
                if (write && !self.can_write()) || (!write && !self.can_read()) {
                    return Err(EBADF);
                }
                if len < 8 {
                    return Err(EINVAL);
                }
            }
            Kind::TimerFd(_) => {
                if write || len < 8 {
                    return Err(EINVAL);
                }
            }
            Kind::Epoll(_) => return Err(EINVAL),
            Kind::PathOnly(_) | Kind::NonVfsPath(_) => return Err(EBADF),
            Kind::ReadPipe(_) if write => return Err(EBADF),
            Kind::WritePipe(_) if !write => return Err(EBADF),
            _ => {}
        }
        Ok(())
    }
    pub fn timerfd(&self) -> Result<&Rc<RefCell<TimerFd>>> {
        match &self.kind {
            Kind::TimerFd(t) => Ok(t),
            _ => Err(EINVAL),
        }
    }
    pub fn epoll(&self) -> Result<&Rc<RefCell<Epoll>>> {
        match &self.kind {
            Kind::Epoll(e) => Ok(e),
            _ => Err(EINVAL),
        }
    }
    pub fn timer_deadline_ticks(&self) -> Option<u64> {
        self.timer_deadline_ticks_depth(0)
    }
    fn timer_deadline_ticks_depth(&self, depth: usize) -> Option<u64> {
        match &self.kind {
            Kind::TimerFd(t) => t.borrow_mut().deadline_ticks(),
            Kind::Epoll(e) => e.borrow().next_deadline_ticks(depth, false),
            _ => None,
        }
    }
    pub fn has_external_wakeup(&self) -> bool {
        self.has_external_wakeup_depth(0)
    }
    fn has_external_wakeup_depth(&self, depth: usize) -> bool {
        if depth >= EPOLL_MAX_DEPTH {
            return false;
        }
        match &self.kind {
            Kind::Node(f) => f.readable() && f.console_io().is_some(),
            Kind::TimerFd(t) => t.borrow_mut().deadline_ticks().is_some(),
            Kind::Epoll(e) => e.borrow().external_wakeup(depth, false),
            // socket 的读写由协议栈轮询推进，算作有效外部唤醒源，
            // 否则无超时的 select/poll/accept 会被判成死锁。
            Kind::Socket(_) => true,
            _ => false,
        }
    }

    pub fn path(&self) -> Option<&str> {
        self.any_node().ok().map(|node| node.path_hint())
    }

    /// 返回 `/proc/<pid>/fd/<n>` 符号链接目标字符串（真实路径、`pipe:[ino]`、`socket:[ino]` 或 `anon_inode:[...]`）。
    pub fn proc_fd_target(&self) -> alloc::string::String {
        match &self.kind {
            Kind::Node(f) | Kind::PathOnly(f) => alloc::string::String::from(f.path_hint()),
            Kind::ReadPipe(p)
            | Kind::WritePipe(p)
            | Kind::NonVfsPath(NonVfsObj::ReadPipe(p) | NonVfsObj::WritePipe(p)) => {
                alloc::format!("pipe:[{}]", p.borrow().ino)
            }
            Kind::SocketPair { rx, .. } | Kind::NonVfsPath(NonVfsObj::SocketPair(rx)) => {
                alloc::format!("socket:[{}]", rx.borrow().ino)
            }
            Kind::EventFd(_) | Kind::NonVfsPath(NonVfsObj::EventFd { .. }) => {
                alloc::string::String::from("anon_inode:[eventfd]")
            }
            Kind::TimerFd(_) | Kind::NonVfsPath(NonVfsObj::TimerFd(_)) => {
                alloc::string::String::from("anon_inode:[timerfd]")
            }
            Kind::Epoll(_) | Kind::NonVfsPath(NonVfsObj::Epoll(_)) => {
                alloc::string::String::from("anon_inode:[eventpoll]")
            }
            Kind::Socket(socket) => alloc::format!("socket:[{}]", Rc::as_ptr(socket) as u64),
        }
    }
    pub fn pipe_space(&self) -> Option<Result<usize>> {
        let pipe = match &self.kind {
            Kind::WritePipe(p) | Kind::SocketPair { tx: p, .. } => p,
            _ => return None,
        };
        let p = pipe.borrow();
        Some(if p.readers > 0 {
            Ok(p.capacity.saturating_sub(p.bytes.len()))
        } else {
            Err(EPIPE)
        })
    }

    fn epoll_hup_err_gen(&self) -> u64 {
        match &self.kind {
            Kind::ReadPipe(p) | Kind::WritePipe(p) => p.borrow().hup_err_gen,
            Kind::SocketPair { rx, tx } => rx
                .borrow()
                .hup_err_gen
                .wrapping_add(tx.borrow().hup_err_gen),
            _ => 0,
        }
    }

    fn epoll_event_gens_depth(&self, depth: usize) -> (u64, u64) {
        if depth >= EPOLL_MAX_DEPTH {
            return (0, 0);
        }
        match &self.kind {
            Kind::ReadPipe(p) => (p.borrow().read_gen, 0),
            Kind::WritePipe(p) => (0, p.borrow().write_gen),
            Kind::SocketPair { rx, tx } => (rx.borrow().read_gen, tx.borrow().write_gen),
            Kind::EventFd(ev) => {
                let e = ev.borrow();
                (e.read_gen, e.write_gen)
            }
            Kind::TimerFd(tf) => {
                let mut t = tf.borrow_mut();
                t.refresh();
                (t.read_gen, 0)
            }
            Kind::Epoll(ep) => ep.borrow().aggregate_event_gens(depth),
            _ => (0, 0),
        }
    }

    pub fn poll_events(&self, requested: i16) -> i16 {
        self.poll_events_depth(requested, 0)
    }
    fn poll_events_depth(&self, requested: i16, depth: usize) -> i16 {
        use super::poll::{ERR, HUP, IN, OUT, RDNORM, WRNORM};
        let (read, write) = (IN | RDNORM, OUT | WRNORM);
        let available = match &self.kind {
            Kind::Node(f) => match f.console_io() {
                Some(console) => {
                    let input = requested & read != 0 && f.readable() && console.read_ready();
                    (if input { read } else { 0 }) | (if f.writable() { write } else { 0 })
                }
                None => read | write,
            },
            Kind::ReadPipe(pipe) => {
                let p = pipe.borrow();
                (if p.bytes.is_empty() { 0 } else { read }) | (if p.writers > 0 { 0 } else { HUP })
            }
            Kind::WritePipe(pipe) => {
                let p = pipe.borrow();
                (if p.bytes.len() < p.capacity { write } else { 0 })
                    | (if p.readers > 0 { 0 } else { ERR })
            }
            Kind::SocketPair { rx, tx } => {
                let r = rx.borrow();
                let t = tx.borrow();
                (if r.bytes.is_empty() { 0 } else { read })
                    | (if r.writers > 0 { 0 } else { HUP })
                    | (if t.bytes.len() < t.capacity { write } else { 0 })
                    | (if t.readers > 0 { 0 } else { ERR })
            }
            // socket 的事件按真实状态上报，和 Linux 一致：对端关闭报 HUP，
            // 只有真的可写才报 OUT。
            Kind::Socket(socket) => {
                let mut events = 0;
                if socket.read_ready() {
                    events |= read;
                }
                if socket.write_ready() {
                    events |= write;
                }
                if socket.hangup() {
                    events |= HUP;
                }
                events
            }
            Kind::EventFd(ev) => {
                let e = ev.borrow();
                (if e.count > 0 { read } else { 0 })
                    | (if e.count < u64::MAX - 1 { write } else { 0 })
            }
            Kind::TimerFd(tf) => {
                let mut t = tf.borrow_mut();
                t.refresh();
                if t.expirations > 0 { read } else { 0 }
            }
            Kind::Epoll(ep) => {
                if ep.borrow().has_ready(depth) {
                    read
                } else {
                    0
                }
            }
            Kind::PathOnly(_) | Kind::NonVfsPath(_) => 0,
        };
        available & (requested | HUP | ERR)
    }
    fn new(kind: Kind, mode: u16, flags: usize) -> Rc<Self> {
        Rc::new(Self {
            kind,
            mode,
            flags: Cell::new(flags),
        })
    }
    pub fn flags(&self) -> usize {
        self.flags.get()
    }
    pub fn set_flags(&self, flags: usize) {
        self.flags
            .set((self.flags.get() & !(NONBLOCK | APPEND)) | (flags & (NONBLOCK | APPEND)));
    }
    pub fn pipe_read_len(&self) -> Option<usize> {
        let pipe = match &self.kind {
            Kind::ReadPipe(p) | Kind::SocketPair { rx: p, .. } => p,
            _ => return None,
        };
        Some(pipe.borrow().bytes.len())
    }
    pub fn is_pipe(&self) -> bool {
        matches!(self.kind, Kind::ReadPipe(_) | Kind::WritePipe(_))
    }
    pub fn is_write_pipe(&self) -> bool {
        matches!(self.kind, Kind::WritePipe(_))
    }
    pub fn same_pipe(&self, other: &Self) -> bool {
        let ptr = |k: &Kind| match k {
            Kind::ReadPipe(p) | Kind::WritePipe(p) => Some(Rc::as_ptr(p)),
            _ => None,
        };
        matches!((ptr(&self.kind), ptr(&other.kind)), (Some(a), Some(b)) if a == b)
    }
    pub fn tee_to(&self, dst: &Self, len: usize) -> Result<usize> {
        let Kind::ReadPipe(src_p) = &self.kind else {
            return Err(EINVAL);
        };
        let Kind::WritePipe(dst_p) = &dst.kind else {
            return Err(EINVAL);
        };
        if Rc::ptr_eq(src_p, dst_p) {
            return Err(EINVAL);
        }
        if len == 0 {
            return Ok(0);
        }
        let src = src_p.borrow();
        let mut out = dst_p.borrow_mut();
        if out.readers == 0 {
            return Err(EPIPE);
        }
        if src.bytes.is_empty() {
            return if src.writers > 0 { Err(EAGAIN) } else { Ok(0) };
        }
        let space = out.capacity.saturating_sub(out.bytes.len());
        if space == 0 {
            return Err(EAGAIN);
        }
        let n = len.min(src.bytes.len()).min(space);
        for &b in src.bytes.iter().take(n) {
            out.bytes.push_back(b);
        }
        if n > 0 {
            out.read_gen = out.read_gen.wrapping_add(1);
        }
        Ok(n)
    }
    /// 非破坏性查看管道头部字节（用于 `splice(pipe -> file)` 避免写失败丢字节）。
    pub fn pipe_peek(&self, dst: &mut [u8]) -> Result<usize> {
        let pipe = match &self.kind {
            Kind::ReadPipe(p) | Kind::SocketPair { rx: p, .. } => p,
            _ => return Err(EBADF),
        };
        let p = pipe.borrow();
        if p.bytes.is_empty() && p.writers > 0 && !dst.is_empty() {
            return Err(EAGAIN);
        }
        let n = dst.len().min(p.bytes.len());
        for (out, &byte) in dst[..n].iter_mut().zip(p.bytes.iter()) {
            *out = byte;
        }
        Ok(n)
    }
    /// 消费管道头部已成功写出的字节。
    pub fn pipe_consume(&self, count: usize) {
        if count == 0 {
            return;
        }
        let pipe = match &self.kind {
            Kind::ReadPipe(p) | Kind::SocketPair { rx: p, .. } => p,
            _ => return,
        };
        let mut p = pipe.borrow_mut();
        let n = count.min(p.bytes.len());
        p.bytes.drain(..n);
        if n > 0 {
            p.write_gen = p.write_gen.wrapping_add(1);
        }
    }
    pub fn read_ready(&self) -> bool {
        match &self.kind {
            Kind::Node(f) => !f.readable() || f.console_io().is_none_or(|c| c.read_ready()),
            Kind::Socket(socket) => socket.read_ready(),
            Kind::ReadPipe(p) | Kind::SocketPair { rx: p, .. } => {
                let p = p.borrow();
                !p.bytes.is_empty() || p.writers == 0
            }
            Kind::EventFd(ev) => ev.borrow().count > 0,
            Kind::TimerFd(tf) => {
                let mut t = tf.borrow_mut();
                t.refresh();
                t.expirations > 0
            }
            Kind::Socket(socket) => socket.read_ready(),
            _ => true,
        }
    }
    pub fn read(&self, dst: &mut [u8]) -> Result<usize> {
        match &self.kind {
            Kind::Node(f) => f.read(dst).map_err(FsError::to_errno),
            Kind::Socket(socket) => socket.read(dst),
            Kind::ReadPipe(p) | Kind::SocketPair { rx: p, .. } => {
                let mut p = p.borrow_mut();
                if p.bytes.is_empty() && p.writers > 0 && !dst.is_empty() {
                    return Err(EAGAIN);
                }
                let n = dst.len().min(p.bytes.len());
                for (out, byte) in dst[..n].iter_mut().zip(p.bytes.drain(..n)) {
                    *out = byte;
                }
                if n > 0 {
                    p.write_gen = p.write_gen.wrapping_add(1);
                }
                Ok(n)
            }
            Kind::EventFd(ev) => {
                if !self.can_read() {
                    return Err(EBADF);
                }
                if dst.len() < 8 {
                    return Err(EINVAL);
                }
                let mut e = ev.borrow_mut();
                if e.count == 0 {
                    return Err(EAGAIN);
                }
                let val = if e.semaphore {
                    e.count -= 1;
                    1
                } else {
                    core::mem::take(&mut e.count)
                };
                e.write_gen = e.write_gen.wrapping_add(1);
                dst[..8].copy_from_slice(&val.to_le_bytes());
                Ok(8)
            }
            Kind::TimerFd(tf) => {
                if dst.len() < 8 {
                    return Err(EINVAL);
                }
                let mut t = tf.borrow_mut();
                t.refresh();
                if t.expirations == 0 {
                    return Err(EAGAIN);
                }
                let count = core::mem::take(&mut t.expirations);
                dst[..8].copy_from_slice(&count.to_le_bytes());
                Ok(8)
            }
            Kind::Epoll(_) => Err(EINVAL),
            _ => Err(EBADF),
        }
    }
    pub fn write(&self, data: &[u8]) -> Result<usize> {
        match &self.kind {
            Kind::Socket(socket) => socket.write(data, None),
            Kind::Node(f) => f
                .write_with_append(data, self.flags() & APPEND != 0)
                .map_err(FsError::to_errno),
            Kind::WritePipe(p) | Kind::SocketPair { tx: p, .. } => {
                let mut p = p.borrow_mut();
                if p.readers == 0 && !data.is_empty() {
                    return Err(EPIPE);
                }
                let n = p.capacity.saturating_sub(p.bytes.len()).min(data.len());
                if n == 0 && !data.is_empty() {
                    return Err(EAGAIN);
                }
                p.bytes.extend(&data[..n]);
                if n > 0 {
                    p.read_gen = p.read_gen.wrapping_add(1);
                }
                Ok(n)
            }
            Kind::EventFd(ev) => {
                if !self.can_write() {
                    return Err(EBADF);
                }
                if data.len() != 8 {
                    return Err(EINVAL);
                }
                let val = u64::from_le_bytes(data[..8].try_into().unwrap());
                if val == u64::MAX {
                    return Err(EINVAL);
                }
                let mut e = ev.borrow_mut();
                if e.count > u64::MAX - 1 - val {
                    return Err(EAGAIN);
                }
                e.count += val;
                // Linux eventfd_write 每次成功写入（含写入 0）均唤醒等待队列并推进读通知代数。
                e.read_gen = e.read_gen.wrapping_add(1);
                Ok(8)
            }
            Kind::TimerFd(_) | Kind::Epoll(_) => Err(EINVAL),
            _ => Err(EBADF),
        }
    }
    pub fn seek(&self, offset: i64, whence: usize) -> Result<usize> {
        if self.is_path_only() {
            return Err(EBADF);
        }
        // Linux eventfd / timerfd / epoll 均使用 noop_llseek，入口仍校验 whence <= SEEK_MAX (4)。
        if self.is_anon_fd() {
            return if whence <= 4 { Ok(0) } else { Err(EINVAL) };
        }
        let f = self.node().map_err(|_| ESPIPE)?;
        let pos = match whence {
            0 => SeekFrom::Start(u64::try_from(offset).map_err(|_| EINVAL)?),
            1 => SeekFrom::Current(offset),
            2 => SeekFrom::End(offset),
            3 | 4 => {
                let st = f.stat().map_err(FsError::to_errno)?;
                if f.console_io().is_some() || matches!(st.kind, NodeKind::Fifo | NodeKind::Socket)
                {
                    return Err(ESPIPE);
                }
                if st.kind == NodeKind::Directory {
                    return Err(EINVAL);
                }
                let off = u64::try_from(offset).map_err(|_| ENXIO)?;
                if off >= st.size {
                    return Err(ENXIO);
                }
                let target = if whence == 3 { off } else { st.size };
                return Ok(f.seek(SeekFrom::Start(target)).map_err(FsError::to_errno)? as usize);
            }
            _ => return Err(EINVAL),
        };
        Ok(f.seek(pos).map_err(FsError::to_errno)? as usize)
    }
    pub fn node(&self) -> Result<&Arc<OpenFileDescription>> {
        match &self.kind {
            Kind::Node(f) => Ok(f),
            Kind::PathOnly(_) | Kind::NonVfsPath(_) => Err(EBADF),
            _ => Err(ENODEV),
        }
    }
    pub fn any_node(&self) -> Result<&Arc<OpenFileDescription>> {
        match &self.kind {
            Kind::Node(f) | Kind::PathOnly(f) => Ok(f),
            _ => Err(ENOTDIR),
        }
    }

    pub fn fs_stats(&self) -> Result<crate::fs::FsStats> {
        use crate::fs::FsStats;
        match &self.kind {
            Kind::Node(f) | Kind::PathOnly(f) => f.stats().map_err(FsError::to_errno),
            Kind::Socket(_) => Ok(FsStats::pseudo(0x534f434b, 4, false)),
            Kind::ReadPipe(_)
            | Kind::WritePipe(_)
            | Kind::NonVfsPath(NonVfsObj::ReadPipe(_) | NonVfsObj::WritePipe(_)) => {
                Ok(FsStats::pseudo(0x50495045, 4, false))
            }
            Kind::SocketPair { .. } | Kind::NonVfsPath(NonVfsObj::SocketPair(_)) => {
                Ok(FsStats::pseudo(0x534f434b, 7, false))
            }
            Kind::EventFd(_)
            | Kind::TimerFd(_)
            | Kind::Epoll(_)
            | Kind::NonVfsPath(
                NonVfsObj::EventFd { .. } | NonVfsObj::TimerFd(_) | NonVfsObj::Epoll(_),
            ) => Ok(FsStats::pseudo(0x0904_1934, 9, false)),
        }
    }

    pub fn metadata(&self) -> Result<Metadata> {
        let (dev, ino, kind) = match &self.kind {
            Kind::Node(f) | Kind::PathOnly(f) => return f.stat().map_err(FsError::to_errno),
            Kind::ReadPipe(p)
            | Kind::WritePipe(p)
            | Kind::NonVfsPath(NonVfsObj::ReadPipe(p) | NonVfsObj::WritePipe(p)) => {
                (4, p.borrow().ino, NodeKind::Fifo)
            }
            Kind::SocketPair { rx, .. } | Kind::NonVfsPath(NonVfsObj::SocketPair(rx)) => {
                (7, rx.borrow().ino, NodeKind::Socket)
            }
            // socket 的 inode 取自对象地址：同一个 socket 每次 fstat 都一样，
            // 不同 socket 之间也不会撞号，dev 和 SocketPair 统一成 7。
            Kind::Socket(socket) => (7, Rc::as_ptr(socket) as u64, NodeKind::Socket),
            Kind::EventFd(e) | Kind::NonVfsPath(NonVfsObj::EventFd { inner: e, .. }) => {
                (9, e.borrow().ino, NodeKind::CharDevice)
            }
            Kind::TimerFd(t) | Kind::NonVfsPath(NonVfsObj::TimerFd(t)) => {
                (9, t.borrow().ino, NodeKind::CharDevice)
            }
            Kind::Epoll(e) | Kind::NonVfsPath(NonVfsObj::Epoll(e)) => {
                (9, e.borrow().ino, NodeKind::CharDevice)
            }
        };
        Ok(Metadata {
            dev,
            ino,
            kind,
            mode: self.mode,
            rdev: 0,
            uid: 0,
            gid: 0,
            nlink: 1,
            size: 0,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
        })
    }
}

#[derive(Clone)]
pub struct Fds {
    table: Rc<RefCell<FdTable<Rc<OpenFile>>>>,
    nofile: Rc<Cell<[usize; 2]>>,
}

impl Fds {
    pub fn fork_copy(&self) -> Self {
        Self {
            table: Rc::new(RefCell::new(self.table.borrow().clone())),
            nofile: Rc::new(Cell::new(self.nofile.get())),
        }
    }
    pub fn nofile_limit(&self) -> &Cell<[usize; 2]> {
        &self.nofile
    }
    fn soft_limit(&self) -> usize {
        self.nofile.get()[0].min(FD_LIMIT)
    }
    pub fn stdio(fs: &BootVolume) -> Result<Self> {
        let mut fds = Self {
            table: Rc::new(RefCell::new(FdTable::new())),
            nofile: Rc::new(Cell::new([FD_LIMIT, FD_LIMIT])),
        };
        let creds = FsCreds::root();
        fds.open_as(fs, PathBase::Root, "/dev/console", 0, 0, &creds)?;
        let out = fds.open_as(fs, PathBase::Root, "/dev/console", 1, 0, &creds)?;
        fds.dup_from(out, 2, false)?;
        Ok(fds)
    }
    fn add(&mut self, file: Rc<OpenFile>, from: usize, cloexec: bool) -> Result<usize> {
        let limit = self.soft_limit();
        let fd = self.table.borrow().free_from(from, limit).ok_or(EMFILE)?;
        self.table.borrow_mut().install(fd, file, cloexec);
        Ok(fd)
    }
    /// 把新建的 socket 装进空闲 FD。`flags` 只保留 O_CLOEXEC/O_NONBLOCK。
    pub fn socket(&mut self, socket: Rc<crate::net::Socket>, flags: usize) -> Result<usize> {
        let file = OpenFile::new(Kind::Socket(socket), 0o0140777, 2 | (flags & NONBLOCK));
        self.add(file, 0, flags & CLOEXEC != 0)
    }
    pub fn get(&self, n: usize) -> Result<Rc<OpenFile>> {
        self.table.borrow().get(n).map_err(FsError::to_errno)
    }

    pub fn open_fd_numbers(&self) -> Vec<usize> {
        self.table.borrow().open_fds()
    }

    pub fn proc_fd_target(&self, fd: usize) -> Option<alloc::string::String> {
        self.table
            .borrow()
            .get_ref(fd)
            .ok()
            .map(|f| f.proc_fd_target())
    }

    /// 返回指定 fd 对应的 VFS `OpenFileDescription`（`Some(Ok(desc))`）或非 VFS 对象标记（`Some(Err(()))`）。
    pub fn proc_fd_vfs_node(
        &self,
        fd: usize,
    ) -> Option<core::result::Result<Arc<OpenFileDescription>, ()>> {
        let table = self.table.borrow();
        let file = table.get_ref(fd).ok()?;
        match &file.kind {
            Kind::Node(f) | Kind::PathOnly(f) => Some(Ok(f.clone())),
            _ => Some(Err(())),
        }
    }

    /// 供跟随指向非 VFS 内核对象的 `/proc/<pid>/fd/<n>` 魔法链接时安装复用句柄。
    pub fn install_existing(&self, file: Rc<OpenFile>, cloexec: bool) -> Result<usize> {
        let limit = self.soft_limit();
        let fd = self.table.borrow().free_from(0, limit).ok_or(EMFILE)?;
        self.table.borrow_mut().install(fd, file, cloexec);
        Ok(fd)
    }
    pub fn close(&mut self, n: usize) -> Result<()> {
        self.table.borrow_mut().close(n).map_err(FsError::to_errno)
    }
    pub fn close_range(
        &mut self,
        first: usize,
        last: usize,
        flags: usize,
    ) -> Result<alloc::vec::Vec<(usize, u64)>> {
        const CLOSE_RANGE_CLOEXEC: usize = 4;
        if flags & !CLOSE_RANGE_CLOEXEC != 0 || first > last {
            return Err(EINVAL);
        }
        let mut closed = alloc::vec::Vec::new();
        let end = last.min(FD_LIMIT - 1);
        if first > end {
            return Ok(closed);
        }
        let mut table = self.table.borrow_mut();
        for fd in first..=end {
            if flags & CLOSE_RANGE_CLOEXEC != 0 {
                let _ = table.set_cloexec(fd, true);
            } else {
                if let Ok(file) = table.get(fd)
                    && let Ok(node) = file.node()
                {
                    closed.push(node.identity());
                }
                let _ = table.close(fd);
            }
        }
        Ok(closed)
    }
    pub fn on_exec(&mut self) -> alloc::vec::Vec<(usize, u64)> {
        self.table
            .borrow_mut()
            .take_cloexec()
            .into_iter()
            .filter_map(|file| file.node().ok().map(|n| n.identity()))
            .collect()
    }
    pub fn dup(&mut self, old: usize) -> Result<usize> {
        let file = self.get(old)?;
        self.add(file, 0, false)
    }
    pub fn dup_from(&mut self, old: usize, from: usize, cloexec: bool) -> Result<usize> {
        let file = self.get(old)?;
        if from >= self.soft_limit() {
            return Err(EINVAL);
        }
        self.add(file, from, cloexec)
    }
    pub fn dup3(&mut self, old: usize, new: usize, flags: usize) -> Result<usize> {
        if flags & !CLOEXEC != 0 {
            return Err(EINVAL);
        }
        if new >= self.soft_limit() {
            return Err(EBADF);
        }
        self.table
            .borrow_mut()
            .dup3(old, new, flags != 0)
            .map_err(FsError::to_errno)
    }
    pub fn fcntl(&mut self, fd: usize, cmd: usize, arg: usize, euid: u32) -> Result<usize> {
        let file = self.get(fd)?;
        match cmd {
            0 | 1030 => self.dup_from(fd, arg, cmd == 1030),
            1 => Ok(usize::from(
                self.table
                    .borrow()
                    .is_cloexec(fd)
                    .map_err(FsError::to_errno)?,
            )),
            2 => {
                self.table
                    .borrow_mut()
                    .set_cloexec(fd, arg & 1 != 0)
                    .map_err(FsError::to_errno)?;
                Ok(0)
            }
            3 => Ok(file.flags()),
            4 => {
                if file.is_path_only() {
                    return Err(EBADF);
                }
                file.set_flags(arg);
                Ok(0)
            }
            1031 => {
                // F_SETPIPE_SZ：非管道返回 EBADF，按不小于单页的 2 的幂向上取整，仅非 root 受 pipe-max-size 限制。
                let pipe = match &file.kind {
                    Kind::ReadPipe(p) | Kind::WritePipe(p) => p,
                    _ => return Err(EBADF),
                };
                let raw = arg as i32;
                if raw < 0 {
                    return Err(EINVAL);
                }
                let target = (raw as usize)
                    .max(PIPE_BUF)
                    .checked_next_power_of_two()
                    .filter(|&v| v <= (1usize << 31))
                    .ok_or(EINVAL)?;
                if euid != 0 && target > PIPE_MAX_SZ {
                    return Err(EPERM);
                }
                let mut p = pipe.borrow_mut();
                if target < p.bytes.len() {
                    return Err(EBUSY);
                }
                if target > p.bytes.capacity() {
                    let additional = target - p.bytes.len();
                    p.bytes.try_reserve(additional).map_err(|_| ENOMEM)?;
                }
                p.capacity = target;
                Ok(target)
            }
            1032 => {
                // F_GETPIPE_SZ
                let pipe = match &file.kind {
                    Kind::ReadPipe(p) | Kind::WritePipe(p) => p,
                    _ => return Err(EBADF),
                };
                Ok(pipe.borrow().capacity)
            }
            _ => Err(EINVAL),
        }
    }
    pub fn eventfd(&mut self, initval: u32, flags: usize) -> Result<usize> {
        if flags & !(EFD_SEMAPHORE | NONBLOCK | CLOEXEC) != 0 {
            return Err(EINVAL);
        }
        let ev = Rc::new(RefCell::new(EventFd {
            ino: NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
            count: u64::from(initval),
            semaphore: flags & EFD_SEMAPHORE != 0,
            read_gen: 0,
            write_gen: 0,
        }));
        self.add(
            OpenFile::new(Kind::EventFd(ev), 0o600, 2 | (flags & NONBLOCK)),
            0,
            flags & CLOEXEC != 0,
        )
    }

    pub fn timerfd(&mut self, clockid: usize, flags: usize) -> Result<usize> {
        if !matches!(clockid, 0 | 1 | 7) || flags & !(NONBLOCK | CLOEXEC) != 0 {
            return Err(EINVAL);
        }
        let tf = Rc::new(RefCell::new(TimerFd {
            ino: NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
            clockid,
            deadline_ns: None,
            interval_ns: 0,
            expirations: 0,
            read_gen: 0,
        }));
        self.add(
            OpenFile::new(Kind::TimerFd(tf), 0o600, 2 | (flags & NONBLOCK)),
            0,
            flags & CLOEXEC != 0,
        )
    }

    pub fn epoll_create(&mut self, flags: usize) -> Result<usize> {
        if flags & !CLOEXEC != 0 {
            return Err(EINVAL);
        }
        let ep = Rc::new(RefCell::new(Epoll {
            ino: NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
            entries: BTreeMap::new(),
            parents: Vec::new(),
            cursor: 0,
            notify_gen: 0,
            retired_gen: 0,
        }));
        self.add(
            OpenFile::new(Kind::Epoll(ep), 0o600, 2),
            0,
            flags & CLOEXEC != 0,
        )
    }

    pub fn pipe(&mut self, flags: usize) -> Result<[i32; 2]> {
        if flags & !(CLOEXEC | NONBLOCK) != 0 {
            return Err(EINVAL);
        }
        let mut bytes = VecDeque::new();
        bytes.try_reserve_exact(PIPE_BUF).map_err(|_| ENOMEM)?;
        let shared = Rc::new(RefCell::new(Pipe {
            ino: NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
            bytes,
            capacity: PIPE_BUF,
            readers: 1,
            writers: 1,
            read_gen: 0,
            write_gen: 0,
            hup_err_gen: 0,
        }));
        let r = self.add(
            OpenFile::new(Kind::ReadPipe(shared.clone()), 0o010400, flags & NONBLOCK),
            0,
            flags & CLOEXEC != 0,
        )?;
        match self.add(
            OpenFile::new(Kind::WritePipe(shared), 0o010200, 1 | (flags & NONBLOCK)),
            0,
            flags & CLOEXEC != 0,
        ) {
            Ok(w) => Ok([r as i32, w as i32]),
            Err(e) => {
                self.close(r)?;
                Err(e)
            }
        }
    }
    pub fn socketpair(&mut self, flags: usize) -> Result<[i32; 2]> {
        if flags & !(CLOEXEC | NONBLOCK) != 0 {
            return Err(EINVAL);
        }
        let make_pipe = || -> Result<Rc<RefCell<Pipe>>> {
            let mut bytes = VecDeque::new();
            bytes.try_reserve_exact(PIPE_BUF).map_err(|_| ENOMEM)?;
            Ok(Rc::new(RefCell::new(Pipe {
                ino: NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
                bytes,
                capacity: PIPE_BUF,
                readers: 1,
                writers: 1,
                read_gen: 0,
                write_gen: 0,
                hup_err_gen: 0,
            })))
        };
        let a_to_b = make_pipe()?;
        let b_to_a = make_pipe()?;
        let mode = 0o140600;
        let open_flags = 2 | (flags & NONBLOCK);
        let fd0 = self.add(
            OpenFile::new(
                Kind::SocketPair {
                    rx: b_to_a.clone(),
                    tx: a_to_b.clone(),
                },
                mode,
                open_flags,
            ),
            0,
            flags & CLOEXEC != 0,
        )?;
        match self.add(
            OpenFile::new(
                Kind::SocketPair {
                    rx: a_to_b,
                    tx: b_to_a,
                },
                mode,
                open_flags,
            ),
            0,
            flags & CLOEXEC != 0,
        ) {
            Ok(fd1) => Ok([fd0 as i32, fd1 as i32]),
            Err(e) => {
                self.close(fd0)?;
                Err(e)
            }
        }
    }
    /// 供 `OPENAT` 区分 `FsError::ExternalFd` 以接管非 VFS 的 `/proc/<pid>/fd/<n>` 魔法链接。
    pub fn open_as_fs_err(
        &self,
        fs: &BootVolume,
        base: PathBase<'_>,
        path: &str,
        flags: usize,
        mode: usize,
        creds: &FsCreds,
    ) -> core::result::Result<usize, core::result::Result<FsError, isize>> {
        let fd = self
            .table
            .borrow()
            .free_from(0, self.soft_limit())
            .ok_or(Err(EMFILE))?;
        const CREAT: usize = 0x40;
        const EXCL: usize = 0x80;
        const TRUNC: usize = 0x200;
        const DIRECTORY: usize = 0x10000;
        const NOFOLLOW: usize = 0x20000;
        const LARGEFILE: usize = 0x8000;
        const NOCTTY: usize = 0x100;
        if flags
            & !(3
                | CREAT
                | EXCL
                | TRUNC
                | APPEND
                | DIRECTORY
                | NOFOLLOW
                | CLOEXEC
                | NONBLOCK
                | LARGEFILE
                | NOCTTY
                | O_PATH)
            != 0
        {
            return Err(Err(EOPNOTSUPP));
        }
        let path_only = flags & O_PATH != 0;
        let mut options = if path_only {
            OpenFlags::PATH
        } else {
            match flags & 3 {
                0 => OpenFlags::RDONLY,
                1 => OpenFlags::WRONLY,
                2 => OpenFlags::RDWR,
                _ => return Err(Err(EINVAL)),
            }
        };
        for (bit, opt) in [
            (CREAT, OpenFlags::CREAT),
            (EXCL, OpenFlags::EXCL),
            (TRUNC, OpenFlags::TRUNC),
            (APPEND, OpenFlags::APPEND),
            (DIRECTORY, OpenFlags::DIRECTORY),
            (NOFOLLOW, OpenFlags::NOFOLLOW),
        ] {
            if flags & bit != 0 {
                options |= opt;
            }
        }
        let node = fs
            .open_at_as_fs_err(base, path, options, mode as u16 & 0o7777, creds)
            .map_err(Ok)?;
        let (kind, keep) = if path_only {
            (
                Kind::PathOnly(node),
                flags & (O_PATH | DIRECTORY | NOFOLLOW),
            )
        } else {
            (
                Kind::Node(node),
                flags & !(CREAT | EXCL | TRUNC | CLOEXEC | NOCTTY),
            )
        };
        self.table
            .borrow_mut()
            .install(fd, OpenFile::new(kind, 0, keep), flags & CLOEXEC != 0);
        Ok(fd)
    }

    pub fn open_as(
        &self,
        fs: &BootVolume,
        base: PathBase<'_>,
        path: &str,
        flags: usize,
        mode: usize,
        creds: &FsCreds,
    ) -> Result<usize> {
        self.open_as_fs_err(fs, base, path, flags, mode, creds)
            .map_err(|e| match e {
                Ok(fs_err) => fs_err.to_errno(),
                Err(errno) => errno,
            })
    }
}
