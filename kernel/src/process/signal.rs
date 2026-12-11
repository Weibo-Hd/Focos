//! 单核进程信号、实时定时器和可中断等待。用户信号帧布局由 HAL 提供。
use super::{
    Action, Pending, Scheduler, Task, Wait,
    abi::{self, Itimerspec, Sigevent, nr},
    error::*,
};
use crate::{hal, mm::address::USER_END};
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};

pub(super) const fn bit(sig: usize) -> u64 {
    1u64 << (sig - 1)
}

#[derive(Clone, Copy)]
pub(super) struct Info {
    pub sig: usize,
    code: i32,
    sender: usize,
    timer_id: Option<i32>,
    overrun: i32,
    value: usize,
}

impl Info {
    pub fn kernel(sig: usize) -> Self {
        Self {
            sig,
            code: 128,
            sender: 0,
            timer_id: None,
            overrun: 0,
            value: 0,
        }
    }
    pub fn timer(sig: usize, timer_id: i32, overrun: i32, value: usize) -> Self {
        Self {
            sig,
            code: -2, // SI_TIMER
            sender: timer_id as usize,
            timer_id: Some(timer_id),
            overrun,
            value,
        }
    }
    pub fn child(pid: usize, status: i32) -> Self {
        let (code, value) = if status == 0xffff {
            (6, 18) // CLD_CONTINUED, SIGCONT
        } else if status & 0xff == 0x7f {
            (5, status >> 8) // CLD_STOPPED
        } else if status & 0x7f == 0 {
            (1, status >> 8)
        } else {
            (2, status & 0x7f)
        };
        Self {
            sig: super::SIGCHLD,
            code,
            sender: pid,
            timer_id: None,
            overrun: 0,
            value: value as usize,
        }
    }
    pub fn fault(sig: usize, address: usize) -> Self {
        Self {
            sig,
            code: 1,
            sender: 0,
            timer_id: None,
            overrun: 0,
            value: address,
        }
    }
    fn encode(self) -> [u8; 128] {
        let mut buf = [0; 128];
        buf[..4].copy_from_slice(&(self.sig as i32).to_le_bytes());
        buf[8..12].copy_from_slice(&self.code.to_le_bytes());
        if let Some(tid) = self.timer_id {
            // SI_TIMER: si_timerid (16..20), si_overrun (20..24), si_value (24..32)
            buf[16..20].copy_from_slice(&tid.to_le_bytes());
            buf[20..24].copy_from_slice(&self.overrun.to_le_bytes());
            buf[24..32].copy_from_slice(&self.value.to_le_bytes());
        } else if matches!(self.sig, 4 | 5 | 7 | 8 | 11) && self.code > 0 {
            buf[16..24].copy_from_slice(&self.value.to_le_bytes());
        } else {
            buf[16..20].copy_from_slice(&(self.sender as i32).to_le_bytes());
            buf[24..32].copy_from_slice(&self.value.to_le_bytes());
        }
        buf
    }
}

#[derive(Default)]
pub(super) struct Signals {
    standard: BTreeMap<usize, Info>,
    realtime: VecDeque<Info>,
    timers: VecDeque<Info>,
    bits: u64,
}
impl Signals {
    fn mask(&self) -> u64 {
        self.bits
    }
    fn recompute_bits(&mut self) {
        let mut bits = 0u64;
        for &sig in self.standard.keys() {
            bits |= bit(sig);
        }
        for info in &self.realtime {
            bits |= bit(info.sig);
        }
        for info in &self.timers {
            bits |= bit(info.sig);
        }
        self.bits = bits;
    }
    fn push_checked(&mut self, info: Info) -> Result<bool> {
        if let Some(tid) = info.timer_id {
            // 内核 POSIX 定时器信号按 timer_id 独立排队，与用户态 rt_sigqueueinfo(si_code = -2) 隔离。
            if self.timers.iter().any(|i| i.timer_id == Some(tid)) {
                return Ok(false);
            }
            if self.timers.len() >= 1024 {
                return Err(EAGAIN);
            }
            self.timers.try_reserve(1).map_err(|_| EAGAIN)?;
            self.timers.push_back(info);
        } else if info.sig < 32 {
            if self.standard.contains_key(&info.sig) {
                return Ok(false);
            }
            self.standard.insert(info.sig, info);
        } else {
            if self.realtime.len() >= 1024 {
                return Err(EAGAIN);
            }
            self.realtime.try_reserve(1).map_err(|_| EAGAIN)?;
            self.realtime.push_back(info);
        }
        self.bits |= bit(info.sig);
        Ok(true)
    }
    fn pop(&mut self, sig: usize) -> Option<Info> {
        let result = if sig < 32 {
            self.standard.remove(&sig).or_else(|| {
                let at = self.timers.iter().position(|i| i.sig == sig)?;
                self.timers.remove(at)
            })
        } else if let Some(at) = self.realtime.iter().position(|i| i.sig == sig) {
            self.realtime.remove(at)
        } else {
            let at = self.timers.iter().position(|i| i.sig == sig)?;
            self.timers.remove(at)
        };
        let has_more = (sig < 32 && self.standard.contains_key(&sig))
            || (sig >= 32 && self.realtime.iter().any(|i| i.sig == sig))
            || self.timers.iter().any(|i| i.sig == sig);
        if !has_more {
            self.bits &= !bit(sig);
        }
        result
    }
    fn discard_collecting_timers(&mut self, sig: usize, timers: &mut alloc::vec::Vec<i32>) {
        if let Some(info) = self.standard.remove(&sig)
            && let Some(tid) = info.timer_id
        {
            timers.push(tid);
        }
        if sig >= 32 {
            self.realtime.retain(|i| {
                if i.sig == sig {
                    if let Some(tid) = i.timer_id {
                        timers.push(tid);
                    }
                    false
                } else {
                    true
                }
            });
        }
        self.timers.retain(|i| {
            if i.sig == sig {
                if let Some(tid) = i.timer_id {
                    timers.push(tid);
                }
                false
            } else {
                true
            }
        });
        self.bits &= !bit(sig);
    }
    fn remove_timer(&mut self, timerid: i32) {
        self.standard
            .retain(|_, info| info.timer_id != Some(timerid));
        self.realtime.retain(|info| info.timer_id != Some(timerid));
        self.timers.retain(|info| info.timer_id != Some(timerid));
        self.recompute_bits();
    }
    fn remove_all_timers(&mut self) {
        self.standard.retain(|_, info| info.timer_id.is_none());
        self.realtime.retain(|info| info.timer_id.is_none());
        self.timers.clear();
        self.recompute_bits();
    }
}

#[derive(Clone, Copy, Default)]
struct IntervalTimer {
    deadline: Option<u64>,
    interval: u64,
}

#[derive(Clone, Copy)]
struct PosixTimer {
    clockid: i32,
    owner_tid: usize,
    frozen_thread_cpu_ns: Option<u64>,
    notify: i32,
    signo: usize,
    value: usize,
    target_tid: Option<usize>,
    deadline_ns: Option<u64>,
    interval_ns: u64,
    overrun: i32,
    last_overrun: i32,
    pending_signal: bool,
}

pub(super) fn cpu_ticks_to_ns(ticks: u64) -> u64 {
    let freq = super::runtime::timer_freq().max(1);
    u64::try_from((u128::from(ticks) * 1_000_000_000) / u128::from(freq)).unwrap_or(u64::MAX)
}

impl PosixTimer {
    fn now_ns(clockid: i32, proc_cpu_ns: u64, thread_cpu_ns: u64) -> u64 {
        match clockid {
            0 => super::runtime::realtime_ns().unwrap_or_else(super::runtime::monotonic_ns),
            2 => proc_cpu_ns,
            3 => thread_cpu_ns,
            _ => super::runtime::monotonic_ns(),
        }
    }

    fn effective_thread_cpu_ns(&self, thread_cpu_ns: u64) -> u64 {
        self.frozen_thread_cpu_ns.unwrap_or(thread_cpu_ns)
    }

    fn deadline_ticks(&self) -> Option<u64> {
        // SIGEV_NONE 不投递信号、无法唤醒任务；CPU 时钟在休眠期间不推进，均不注册墙钟硬件唤醒期限。
        if self.notify == 1 || matches!(self.clockid, 2 | 3) {
            return None;
        }
        let dl = self.deadline_ns?;
        let now_ticks = hal::read_time();
        let now_ns = Self::now_ns(self.clockid, 0, 0);
        if dl <= now_ns {
            return Some(now_ticks);
        }
        let rem_ns = dl - now_ns;
        let freq = super::runtime::timer_freq();
        let rem_ticks = (u128::from(rem_ns) * u128::from(freq)).div_ceil(1_000_000_000);
        Some(now_ticks.saturating_add(u64::try_from(rem_ticks).unwrap_or(u64::MAX)))
    }

    fn poll_fire(
        &mut self,
        current_tid: usize,
        proc_cpu_ns: u64,
        thread_cpu_ns: u64,
    ) -> Option<(Option<usize>, Info)> {
        if self.clockid == 3
            && (self.frozen_thread_cpu_ns.is_some() || self.owner_tid != current_tid)
        {
            return None;
        }
        let dl = self.deadline_ns?;
        let now = Self::now_ns(
            self.clockid,
            proc_cpu_ns,
            self.effective_thread_cpu_ns(thread_cpu_ns),
        );
        if now < dl {
            return None;
        }
        let extra = if let Some(q) = (now - dl).checked_div(self.interval_ns) {
            let ticks = q + 1;
            self.deadline_ns = Some(dl.saturating_add(ticks.saturating_mul(self.interval_ns)));
            i32::try_from(q).unwrap_or(i32::MAX)
        } else {
            self.deadline_ns = None;
            0
        };
        if self.notify == 1 {
            // SIGEV_NONE：不产生或排队信号，Linux 下 timer_getoverrun 恒返回 0。
            return None;
        }
        if self.pending_signal {
            self.overrun = self.overrun.saturating_add(1).saturating_add(extra);
            return None;
        }
        self.overrun = extra;
        self.pending_signal = true;
        Some((
            self.target_tid,
            Info::timer(self.signo, 0, self.overrun, self.value),
        ))
    }

    fn remaining_and_interval(&self, proc_cpu_ns: u64, thread_cpu_ns: u64) -> (u64, u64) {
        let Some(dl) = self.deadline_ns else {
            return (0, 0);
        };
        let rem = dl.saturating_sub(Self::now_ns(
            self.clockid,
            proc_cpu_ns,
            self.effective_thread_cpu_ns(thread_cpu_ns),
        ));
        (rem, self.interval_ns)
    }
}

#[derive(Default)]
pub(super) struct GroupSignals {
    pending: Signals,
    timers: [IntervalTimer; 3],
    posix_timers: BTreeMap<i32, PosixTimer>,
    next_timer_id: i32,
    pub stopped: bool,
    pub wait_status: Option<i32>,
    pub parent_notice: Option<i32>,
}

impl GroupSignals {
    fn set_stopped(&mut self, stopped: bool, status: i32) {
        if self.stopped != stopped {
            self.stopped = stopped;
            self.wait_status = Some(status);
            self.parent_notice = Some(status);
        }
    }

    fn resume_for(&mut self, sig: usize) {
        if sig == 18 {
            self.set_stopped(false, 0xffff);
        } else if sig == 9 {
            self.stopped = false;
        }
    }
}

fn duration(sec: i64, sub: i64, scale: u64, frequency: u64) -> Result<u64> {
    if sec < 0 || sub < 0 || sub as u64 >= scale {
        return Err(EINVAL);
    }
    let ticks =
        sec as u128 * frequency as u128 + (sub as u128 * frequency as u128).div_ceil(scale as u128);
    u64::try_from(ticks).map_err(|_| EOVERFLOW)
}

pub(super) fn timespec(memory: &super::Memory, addr: usize, frequency: u64) -> Result<u64> {
    let mut bytes = [0; 16];
    memory.read(addr, &mut bytes)?;
    duration(
        i64::from_le_bytes(bytes[..8].try_into().unwrap()),
        i64::from_le_bytes(bytes[8..].try_into().unwrap()),
        1_000_000_000,
        frequency,
    )
}

fn pair(ticks: u64, scale: u64, hz: u64) -> [u8; 16] {
    let mut b = [0; 16];
    b[..8].copy_from_slice(&(ticks / hz).to_le_bytes());
    b[8..].copy_from_slice(
        &((u128::from(ticks % hz) * scale as u128 / hz as u128) as u64).to_le_bytes(),
    );
    b
}

pub(super) type DirectedTimerSignal = (
    alloc::rc::Rc<core::cell::RefCell<GroupSignals>>,
    usize,
    Info,
);

#[derive(Default)]
pub(super) struct TimerUpdates {
    pub directed: alloc::vec::Vec<DirectedTimerSignal>,
    pub stop_cont: alloc::vec::Vec<(usize, usize)>,
    pub changed: bool,
}

impl Task {
    pub(super) fn ignores(&self, sig: usize) -> bool {
        let handler = self.signal_action(sig).handler;
        if self.tgid == 1 && handler == 0 {
            return true;
        }
        handler == 1 || handler == 0 && matches!(sig, 17 | 18 | 23 | 28)
    }
    pub(super) fn is_default_stop(&self, sig: usize) -> bool {
        self.tgid != 1 && (19..=22).contains(&sig) && self.signal_action(sig).handler == 0
    }
    pub(super) fn discard_signal(&mut self, sig: usize) {
        let mut dropped_timers = alloc::vec::Vec::new();
        self.pending
            .discard_collecting_timers(sig, &mut dropped_timers);
        if self.claimed.is_some_and(|info| info.sig == sig)
            && let Some(info) = self.claimed.take()
            && let Some(tid) = info.timer_id
        {
            dropped_timers.push(tid);
        }
        {
            let mut g = self.group_signals.borrow_mut();
            g.pending
                .discard_collecting_timers(sig, &mut dropped_timers);
            for tid in dropped_timers {
                if let Some(pt) = g.posix_timers.get_mut(&tid) {
                    pt.pending_signal = false;
                }
            }
        }
    }
    pub(super) fn clear_stop_cont_conflict(&mut self, sig: usize) {
        if matches!(sig, 9 | 18) {
            self.group_signals.borrow_mut().resume_for(sig);
            for s in 19..=22 {
                self.discard_signal(s);
            }
        } else if (19..=22).contains(&sig) {
            self.discard_signal(18);
        }
    }
    pub(super) fn consume_default_stop(&mut self) -> bool {
        if let Some(sig) = self.next_signal()
            && self.is_default_stop(sig)
        {
            let _ = self.take_signal(sig);
            self.group_signals
                .borrow_mut()
                .set_stopped(true, (sig as i32) << 8 | 0x7f);
            return true;
        }
        false
    }
    pub(super) fn queue_thread_signal(&mut self, info: Info) -> Result<()> {
        let _ = self.queue_thread_signal_checked(info)?;
        Ok(())
    }
    fn queue_thread_signal_checked(&mut self, info: Info) -> Result<bool> {
        if !self.ignores(info.sig) || self.signal_mask & bit(info.sig) != 0 {
            return self.pending.push_checked(info);
        }
        Ok(false)
    }
    pub(super) fn queue_group_signal(&self, info: Info) -> Result<()> {
        let _ = self.queue_group_signal_checked(info, self.signal_mask)?;
        Ok(())
    }
    fn queue_group_signal_checked(&self, info: Info, group_blocked_mask: u64) -> Result<bool> {
        let mut group = self.group_signals.borrow_mut();
        if !self.ignores(info.sig) || (self.signal_mask | group_blocked_mask) & bit(info.sig) != 0 {
            return group.pending.push_checked(info);
        }
        Ok(false)
    }
    pub(super) fn pending_mask(&self) -> u64 {
        self.pending.mask()
            | self.group_signals.borrow().pending.mask()
            | self.claimed.map_or(0, |s| bit(s.sig))
    }
    pub(super) fn claim_interrupt(&mut self) {
        if self.claimed.is_none()
            && let Some(sig) = self.next_signal()
        {
            self.claimed = self.take_signal(sig);
        }
    }
    pub(super) fn next_signal(&mut self) -> Option<usize> {
        let mut mask = self.pending_mask() & !self.signal_mask;
        let mut next = None;
        while mask != 0 {
            let sig = mask.trailing_zeros() as usize + 1;
            if self.ignores(sig) {
                self.discard_signal(sig);
            } else if next.is_none() {
                next = Some(sig);
            }
            mask &= mask - 1;
        }
        next
    }
    pub(super) fn take_matching(&mut self, mask: u64) -> Option<Info> {
        let found = self.pending_mask() & mask;
        if found == 0 {
            return None;
        }
        self.take_signal(found.trailing_zeros() as usize + 1)
    }
    fn apply_timer_stop_cont(&mut self, sig: usize) -> bool {
        if matches!(sig, 9 | 18 | 19..=22) {
            let was_stopped = self.group_signals.borrow().stopped;
            self.clear_stop_cont_conflict(sig);
            return was_stopped && !self.group_signals.borrow().stopped;
        }
        false
    }
    pub(super) fn clear_posix_timers(&mut self) {
        self.pending.remove_all_timers();
        if self.claimed.is_some_and(|info| info.timer_id.is_some()) {
            self.claimed = None;
        }
        let mut g = self.group_signals.borrow_mut();
        g.pending.remove_all_timers();
        g.posix_timers.clear();
    }
    pub(super) fn freeze_thread_cpu_timers(&self, final_cpu_ns: u64) {
        let mut g = self.group_signals.borrow_mut();
        for pt in g.posix_timers.values_mut() {
            if pt.clockid == 3 && pt.owner_tid == self.pid && pt.frozen_thread_cpu_ns.is_none() {
                pt.frozen_thread_cpu_ns = Some(final_cpu_ns);
            }
        }
    }
    pub(super) fn stopped_wake_timer_deadline(
        &self,
        mut is_live_tid: impl FnMut(usize) -> bool,
    ) -> Option<u64> {
        let g = self.group_signals.borrow();
        g.posix_timers
            .values()
            .filter(|pt| matches!(pt.signo, 9 | 18) && pt.target_tid.is_none_or(&mut is_live_tid))
            .filter_map(PosixTimer::deadline_ticks)
            .min()
    }
    fn take_signal(&mut self, sig: usize) -> Option<Info> {
        if self.claimed.is_some_and(|info| info.sig == sig) {
            return self.claimed.take();
        }
        let mut info = self
            .pending
            .pop(sig)
            .or_else(|| self.group_signals.borrow_mut().pending.pop(sig))?;
        if let Some(tid) = info.timer_id {
            // SI_TIMER：首次从 pending 取出时把最新累计的 overrun 写入 siginfo 并结算到 last_overrun。
            let mut g = self.group_signals.borrow_mut();
            if let Some(pt) = g.posix_timers.get_mut(&tid) {
                info.overrun = pt.overrun;
                pt.last_overrun = pt.overrun;
                pt.overrun = 0;
                pt.pending_signal = false;
            }
        }
        Some(info)
    }
    pub(super) fn timer_deadline(&self, mut is_live_tid: impl FnMut(usize) -> bool) -> Option<u64> {
        let g = self.group_signals.borrow();
        let itimer_min = g.timers.iter().filter_map(|t| t.deadline).min();
        let posix_min = g
            .posix_timers
            .values()
            .filter(|pt| pt.target_tid.is_none_or(&mut is_live_tid))
            .filter_map(PosixTimer::deadline_ticks)
            .min();
        match (itimer_min, posix_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    pub(super) fn update_timer(
        &mut self,
        proc_cpu_ns: u64,
        thread_cpu_ns: u64,
        group_blocked_mask: u64,
    ) -> TimerUpdates {
        const TIMER_SIGS: [usize; 3] = [14, 26, 27]; // SIGALRM, SIGVTALRM, SIGPROF
        let now = hal::read_time();
        let mut fired = [false; 3];
        let mut posix_group = alloc::vec::Vec::new();
        let mut posix_directed = alloc::vec::Vec::new();
        {
            let mut g = self.group_signals.borrow_mut();
            for (slot, hit) in g.timers.iter_mut().zip(fired.iter_mut()) {
                let Some(end) = slot.deadline else { continue };
                if now < end {
                    continue;
                }
                slot.deadline = if slot.interval == 0 {
                    None
                } else {
                    now.checked_add(slot.interval - (now - end) % slot.interval)
                };
                *hit = true;
            }
            for (&id, pt) in g.posix_timers.iter_mut() {
                if let Some((target_tid, mut info)) =
                    pt.poll_fire(self.pid, proc_cpu_ns, thread_cpu_ns)
                {
                    info.sender = id as usize;
                    info.timer_id = Some(id);
                    if let Some(tid) = target_tid {
                        posix_directed.push((tid, info));
                    } else {
                        posix_group.push(info);
                    }
                }
            }
        }
        let mut updates = TimerUpdates::default();
        for (hit, sig) in fired.into_iter().zip(TIMER_SIGS) {
            if hit
                && matches!(
                    self.queue_group_signal_checked(Info::kernel(sig), group_blocked_mask),
                    Ok(true)
                )
            {
                updates.changed = true;
            }
        }
        for info in posix_group {
            if matches!(info.sig, 9 | 18 | 19..=22) {
                updates.changed |= self.apply_timer_stop_cont(info.sig);
                updates.stop_cont.push((self.tgid, info.sig));
            }
            if matches!(
                self.queue_group_signal_checked(info, group_blocked_mask),
                Ok(true)
            ) {
                updates.changed = true;
            } else if let Some(pt) = self
                .group_signals
                .borrow_mut()
                .posix_timers
                .get_mut(&(info.sender as i32))
            {
                pt.pending_signal = false;
            }
        }
        for (tid, info) in posix_directed {
            if tid == self.pid {
                if matches!(info.sig, 9 | 18 | 19..=22) {
                    updates.changed |= self.apply_timer_stop_cont(info.sig);
                    updates.stop_cont.push((self.tgid, info.sig));
                }
                if !matches!(self.queue_thread_signal_checked(info), Ok(true))
                    && let Some(pt) = self
                        .group_signals
                        .borrow_mut()
                        .posix_timers
                        .get_mut(&(info.sender as i32))
                {
                    pt.pending_signal = false;
                }
            } else {
                updates
                    .directed
                    .push((self.group_signals.clone(), tid, info));
            }
        }
        updates
    }
    pub(super) fn itimer(
        &mut self,
        nr: usize,
        which: usize,
        new: usize,
        old: usize,
        hz: u64,
    ) -> Result<Action> {
        let idx = match which as i32 {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => return Err(EINVAL),
        };
        let mem = self.memory.borrow();
        let values = if nr == nr::SETITIMER {
            let mut b = [0u8; 32];
            if new != 0 {
                mem.read(new, &mut b)?;
            }
            let word = |i: usize| i64::from_le_bytes(b[i..i + 8].try_into().unwrap());
            Some((
                duration(word(0), word(8), 1_000_000, hz)?,
                duration(word(16), word(24), 1_000_000, hz)?,
            ))
        } else {
            None
        };
        let now = hal::read_time();
        let mut g = self.group_signals.borrow_mut();
        let slot = &mut g.timers[idx];
        let out = if nr == nr::GETITIMER { new } else { old };
        if nr == nr::GETITIMER || out != 0 {
            let buf = [
                pair(slot.interval, 1_000_000, hz),
                pair(
                    slot.deadline.unwrap_or(now).saturating_sub(now),
                    1_000_000,
                    hz,
                ),
            ];
            mem.write(out, buf.as_flattened())?;
        }
        if let Some((interval, value)) = values {
            slot.deadline = if value == 0 {
                None
            } else {
                Some(now.checked_add(value).ok_or(EOVERFLOW)?)
            };
            slot.interval = interval;
        }
        Ok(Action::Return(0))
    }
    pub(super) fn interrupt_wait(&mut self, wait: &mut Wait, hz: u64) {
        let restart = self
            .next_signal()
            .is_some_and(|s| self.signal_action(s).flags & abi::SA_RESTART != 0);
        match wait {
            Wait::Child(_) | Wait::Read(_) | Wait::PipeWrite(_) | Wait::FileLock { .. }
                if restart =>
            {
                return;
            }
            Wait::Futex(f) if restart && f.deadline.is_none() => return,
            Wait::Pending(Pending::Write(w)) if w.written() > 0 => {
                self.finish(w.written() as isize);
                return;
            }
            Wait::Pending(Pending::Write(_)) if restart => return,
            Wait::Pending(Pending::EventFdWrite(w)) if w.written() > 0 => {
                self.finish(w.written() as isize);
                return;
            }
            Wait::Pending(Pending::EventFdWrite(_)) if restart => return,
            Wait::Pending(Pending::FdRead(_)) if restart => return,
            Wait::Pending(Pending::Poll(p)) => {
                if let Err(error) = p.interrupt(self, hz) {
                    self.finish(-error);
                    return;
                }
            }
            Wait::Pending(Pending::Epoll(e)) => {
                e.interrupt(self);
            }
            Wait::Until(end, rem) if *rem != 0 => {
                let b = pair(end.saturating_sub(hal::read_time()), 1_000_000_000, hz);
                if self.memory.borrow().write(*rem, &b).is_err() {
                    self.finish(-EFAULT);
                    return;
                }
            }
            _ => {}
        }
        self.finish(-EINTR);
    }
    fn on_altstack(&self, sp: usize) -> bool {
        self.altstack[1] == 0 && sp.wrapping_sub(self.altstack[0]) < self.altstack[2]
    }
    fn stack_state(&self) -> [usize; 3] {
        let mut alt = self.altstack;
        if self.on_altstack(self.context.stack()) {
            alt[1] = 1;
        }
        alt
    }
    fn normalize_alt(alt: [usize; 3]) -> Result<[usize; 3]> {
        match alt[1] as u32 {
            2 => Ok([0, 2, 0]),
            0 | 1 => {
                if alt[2] < 2048 {
                    return Err(ENOMEM);
                }
                if alt[0].checked_add(alt[2]).is_none_or(|end| end > USER_END) {
                    return Err(EINVAL);
                }
                Ok([alt[0], 0, alt[2]])
            }
            _ => Err(EINVAL),
        }
    }
    pub(super) fn sigaltstack(&mut self, new: usize, old: usize) -> Result<Action> {
        let m = self.memory.borrow();
        let next = if new != 0 {
            if self.on_altstack(self.context.stack()) {
                return Err(EPERM);
            }
            let mut b = [0; 24];
            m.read(new, &mut b)?;
            Some(Self::normalize_alt(core::array::from_fn(|i| {
                usize::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap())
            }))?)
        } else {
            None
        };
        if old != 0 {
            m.write(
                old,
                self.stack_state().map(usize::to_le_bytes).as_flattened(),
            )?;
        }
        if let Some(alt) = next {
            self.altstack = alt;
        }
        Ok(Action::Return(0))
    }
    pub(super) fn deliver_signal(&mut self) -> Option<i32> {
        let sig = self.next_signal()?;
        let info = self.take_signal(sig)?;
        let act = self.signal_action(sig);
        if act.handler == 0 {
            if (19..=22).contains(&sig) {
                self.group_signals
                    .borrow_mut()
                    .set_stopped(true, (sig as i32) << 8 | 0x7f);
                return None;
            }
            return Some(sig as i32);
        }
        let sp = self.context.stack();
        let alt = self.stack_state();
        let top = if act.flags & abi::SA_ONSTACK != 0 && alt[1] == 0 {
            alt[0] + alt[2]
        } else {
            sp
        };
        let Some(base) = top.checked_sub(hal::SIGNAL_FRAME_BYTES).map(|v| v & !15) else {
            return Some(11);
        };
        let frame = self.context.signal_frame(
            info.encode(),
            self.restore_mask.take().unwrap_or(self.signal_mask),
            alt,
        );
        if self.memory.borrow().write(base, &frame).is_err() {
            return Some(11);
        }
        self.signal_mask |= act.mask;
        if act.flags & abi::SA_NODEFER == 0 {
            self.signal_mask |= bit(sig);
        }
        if act.flags & abi::SA_RESETHAND != 0 {
            self.signal_actions.borrow_mut().remove(&sig);
        }
        self.context
            .start_handler(sig, act.handler, base, super::memory::SIGNAL_RETURN);
        None
    }
    pub(super) fn return_from_handler(&mut self) -> Result<Action> {
        let mut frame = [0; hal::SIGNAL_FRAME_BYTES];
        let base = self.context.stack();
        if base & 15 != 0 || self.memory.borrow().read(base, &mut frame).is_err() {
            return Ok(Action::Exit(11));
        }
        let Some((mask, alt)) = self.context.restore_signal_frame(&frame, USER_END) else {
            return Ok(Action::Exit(11));
        };
        self.signal_mask = mask & !abi::UNMASKABLE_SIGNALS;
        if let Ok(a) = Self::normalize_alt(alt) {
            self.altstack = a;
        }
        Ok(Action::Restored)
    }
    pub(super) fn write_siginfo(&self, addr: usize, info: Info) -> Result<usize> {
        if addr != 0 {
            self.memory.borrow().write(addr, &info.encode())?;
        }
        Ok(info.sig)
    }
    pub(super) fn signal_wait(&mut self, nr: usize, args: [usize; 6], hz: u64) -> Result<Action> {
        let [a, b, c, d, _, _] = args;
        let size = match nr {
            nr::RT_SIGTIMEDWAIT => d,
            _ => b,
        };
        if size != 8 {
            return Err(EINVAL);
        }
        if nr == nr::RT_SIGPENDING {
            self.memory
                .borrow()
                .write(a, &(self.pending_mask() & self.signal_mask).to_le_bytes())?;
            return Ok(Action::Return(0));
        }
        let mut data = [0; 8];
        self.memory.borrow().read(a, &mut data)?;
        let set = u64::from_le_bytes(data) & !abi::UNMASKABLE_SIGNALS;
        if nr == nr::RT_SIGSUSPEND {
            self.restore_mask = Some(core::mem::replace(&mut self.signal_mask, set));
            return Ok(Action::Block(Wait::Suspend));
        }
        let until = if c != 0 {
            Some(hal::read_time().saturating_add(timespec(&self.memory.borrow(), c, hz)?))
        } else {
            None
        };
        if b != 0 {
            self.memory.borrow().check(b, 128, true)?;
        }
        if let Some(info) = self.take_matching(set) {
            return Ok(Action::Return(self.write_siginfo(b, info)?));
        }
        if until.is_some_and(|t| hal::read_time() >= t) {
            return Err(EAGAIN);
        }
        Ok(Action::Block(Wait::SignalSet(set, b, until)))
    }
}

impl Scheduler {
    pub(super) fn send_signal(
        &mut self,
        task: &mut Task,
        nr: usize,
        a: usize,
        b: usize,
        c: usize,
    ) -> Result<Action> {
        self.send_signal_with_info(task, nr, a, b, c, None)
    }

    pub(super) fn send_queued_signal(
        &mut self,
        task: &mut Task,
        pid: i32,
        sig: i32,
        code: i32,
        value: usize,
    ) -> Result<Action> {
        self.send_signal_with_info(
            task,
            nr::KILL,
            pid as usize,
            sig as usize,
            0,
            Some((code, value)),
        )
    }

    fn send_signal_with_info(
        &mut self,
        task: &mut Task,
        nr: usize,
        a: usize,
        b: usize,
        c: usize,
        queued: Option<(i32, usize)>,
    ) -> Result<Action> {
        let sig = (if nr == nr::TGKILL { c } else { b }) as i32;
        if !(0..=64).contains(&sig) {
            return Err(EINVAL);
        }
        let target = (if nr == nr::TGKILL { b } else { a }) as i32;
        if nr != nr::KILL && (target <= 0 || (nr == nr::TGKILL && a as i32 <= 0)) {
            return Err(EINVAL);
        }
        let sender = task.tgid;
        let pg = task.group;
        let matches = |t: &Task| {
            if nr != nr::KILL {
                t.pid == target as usize && (nr != nr::TGKILL || t.tgid == a as u32 as usize)
            } else {
                match target {
                    0 => t.group == pg,
                    -1 => t.tgid != 1 && t.tgid != sender,
                    n if n < 0 => t.group == n.unsigned_abs() as usize,
                    n => t.tgid == n as usize,
                }
            }
        };
        let (code, value) = queued.unwrap_or((if nr == nr::KILL { 0 } else { -6 }, 0));
        let info = Info {
            sig: sig as usize,
            code,
            sender,
            timer_id: None,
            overrun: 0,
            value,
        };
        let mut found = false;
        let mut sent = BTreeSet::new();
        for t in self
            .ready
            .iter_mut()
            .chain(self.blocked.iter_mut().map(|(t, _)| t))
            .chain(core::iter::once(&mut *task))
        {
            if !matches(t) {
                continue;
            }
            found = true;
            if sig != 0 {
                if nr == nr::KILL {
                    if sent.insert(t.tgid) {
                        t.queue_group_signal(info)?;
                    }
                    if target > 0 {
                        break;
                    }
                } else {
                    sent.insert(t.tgid);
                    t.queue_thread_signal(info)?;
                }
            }
        }
        if sig != 0 && matches!(sig, 9 | 18 | 19..=22) && !sent.is_empty() {
            for t in self
                .ready
                .iter_mut()
                .chain(self.blocked.iter_mut().map(|(t, _)| t))
                .chain(core::iter::once(&mut *task))
            {
                if sent.contains(&t.tgid) {
                    t.clear_stop_cont_conflict(sig as usize);
                }
            }
        }
        if !found
            && !self
                .zombies
                .iter()
                .any(|z| nr == nr::KILL && target > 0 && z.pid == target as usize)
        {
            return Err(ESRCH);
        }
        Ok(Action::Return(0))
    }

    pub(super) fn group_blocked_mask(&self, tgid: usize, extra: Option<&Task>) -> u64 {
        self.live()
            .chain(extra)
            .filter(|t| t.tgid == tgid)
            .fold(0u64, |acc, t| acc | t.signal_mask)
    }

    fn clear_group_stop_cont_conflict(
        &mut self,
        tgid: usize,
        sig: usize,
        running: Option<&mut Task>,
    ) -> bool {
        if !matches!(sig, 9 | 18 | 19..=22) {
            return false;
        }
        let mut resumed = false;
        for t in self
            .ready
            .iter_mut()
            .chain(self.blocked.iter_mut().map(|(t, _)| t))
            .chain(running)
        {
            if t.tgid == tgid {
                resumed |= t.apply_timer_stop_cont(sig);
            }
        }
        resumed
    }

    pub(super) fn dispatch_timer_updates(
        &mut self,
        updates: TimerUpdates,
        mut running: Option<&mut Task>,
    ) -> bool {
        let mut woke_blocked = updates.changed;
        for (tgid, sig) in updates.stop_cont {
            woke_blocked |= self.clear_group_stop_cont_conflict(tgid, sig, running.as_deref_mut());
        }
        for (group, tid, info) in updates.directed {
            let mut target_tgid = None;
            let queued = if let Some(target) = running.as_deref_mut().filter(|t| t.pid == tid) {
                target_tgid = Some(target.tgid);
                woke_blocked |= target.apply_timer_stop_cont(info.sig);
                matches!(target.queue_thread_signal_checked(info), Ok(true))
            } else if let Some(target) = self.ready.iter_mut().find(|t| t.pid == tid) {
                target_tgid = Some(target.tgid);
                woke_blocked |= target.apply_timer_stop_cont(info.sig);
                matches!(target.queue_thread_signal_checked(info), Ok(true))
            } else if let Some((target, _)) = self.blocked.iter_mut().find(|(t, _)| t.pid == tid) {
                target_tgid = Some(target.tgid);
                let resumed = target.apply_timer_stop_cont(info.sig);
                let ok = matches!(target.queue_thread_signal_checked(info), Ok(true));
                woke_blocked |= ok || resumed;
                ok
            } else {
                false
            };
            if let Some(tgid) = target_tgid
                && matches!(info.sig, 9 | 18 | 19..=22)
            {
                woke_blocked |=
                    self.clear_group_stop_cont_conflict(tgid, info.sig, running.as_deref_mut());
            }
            if !queued
                && let Some(pt) = group
                    .borrow_mut()
                    .posix_timers
                    .get_mut(&(info.sender as i32))
            {
                pt.pending_signal = false;
            }
        }
        woke_blocked
    }

    fn refresh_posix_timer_for_owner(
        &mut self,
        task: &mut Task,
        timerid: i32,
        owner_tid: usize,
        proc_cpu_ns: u64,
        thread_cpu_ns: u64,
    ) {
        let fired = task
            .group_signals
            .borrow_mut()
            .posix_timers
            .get_mut(&timerid)
            .and_then(|pt| {
                pt.poll_fire(owner_tid, proc_cpu_ns, thread_cpu_ns)
                    .map(|(target_tid, mut info)| {
                        info.sender = timerid as usize;
                        info.timer_id = Some(timerid);
                        (target_tid, info)
                    })
            });
        let Some((target_tid, info)) = fired else {
            return;
        };
        let mut updates = TimerUpdates::default();
        if let Some(tid) = target_tid {
            if tid == task.pid {
                if matches!(info.sig, 9 | 18 | 19..=22) {
                    updates.stop_cont.push((task.tgid, info.sig));
                }
                if !matches!(task.queue_thread_signal_checked(info), Ok(true))
                    && let Some(pt) = task
                        .group_signals
                        .borrow_mut()
                        .posix_timers
                        .get_mut(&timerid)
                {
                    pt.pending_signal = false;
                }
            } else {
                updates
                    .directed
                    .push((task.group_signals.clone(), tid, info));
            }
        } else {
            let group_mask = self.group_blocked_mask(task.tgid, Some(task));
            if matches!(info.sig, 9 | 18 | 19..=22) {
                updates.stop_cont.push((task.tgid, info.sig));
            }
            if !matches!(task.queue_group_signal_checked(info, group_mask), Ok(true))
                && let Some(pt) = task
                    .group_signals
                    .borrow_mut()
                    .posix_timers
                    .get_mut(&timerid)
            {
                pt.pending_signal = false;
            }
        }
        self.dispatch_timer_updates(updates, Some(task));
    }

    fn withdraw_posix_timer_signals(&mut self, task: &mut Task, timerid: i32) {
        task.group_signals
            .borrow_mut()
            .pending
            .remove_timer(timerid);
        task.pending.remove_timer(timerid);
        if task
            .claimed
            .is_some_and(|info| info.timer_id == Some(timerid))
        {
            task.claimed = None;
        }
        let tgid = task.tgid;
        for t in self
            .ready
            .iter_mut()
            .chain(self.blocked.iter_mut().map(|(t, _)| t))
        {
            if t.tgid == tgid {
                t.pending.remove_timer(timerid);
                if t.claimed.is_some_and(|info| info.timer_id == Some(timerid)) {
                    t.claimed = None;
                }
            }
        }
    }

    pub(super) fn timer_create(
        &self,
        task: &Task,
        clockid: i32,
        sevp: usize,
        timerid_ptr: usize,
    ) -> Result<usize> {
        match clockid {
            0 | 1 | 2 | 3 | 7 => {}
            4..=6 => return Err(EOPNOTSUPP),
            _ => return Err(EINVAL),
        }
        let mem = task.memory.borrow();
        mem.check(timerid_ptr, 4, true)?;
        let (notify, signo, value, target_tid, use_id_as_value) = if sevp == 0 {
            (0i32, 14usize, 0usize, None, true)
        } else {
            let mut raw = [0u8; Sigevent::SIZE];
            mem.read(sevp, &mut raw)?;
            let ev = Sigevent::from_bytes(&raw);
            let val = ev.sigev_value as usize;
            let sig = ev.sigev_signo;
            let notify = ev.sigev_notify;
            let tid = ev.sigev_notify_tid;
            match notify {
                0 => {
                    // SIGEV_SIGNAL
                    if !(1..=64).contains(&sig) {
                        return Err(EINVAL);
                    }
                    (notify, sig as usize, val, None, false)
                }
                1 => (notify, 0usize, val, None, false), // SIGEV_NONE
                4 => {
                    // SIGEV_THREAD_ID
                    if !(1..=64).contains(&sig) || tid <= 0 {
                        return Err(EINVAL);
                    }
                    let tid = tid as usize;
                    let valid =
                        tid == task.pid || self.live().any(|t| t.pid == tid && t.tgid == task.tgid);
                    if !valid {
                        return Err(EINVAL);
                    }
                    (notify, sig as usize, val, Some(tid), false)
                }
                _ => return Err(EINVAL),
            }
        };
        let mut g = task.group_signals.borrow_mut();
        if g.posix_timers.len() >= 1024 {
            return Err(EAGAIN);
        }
        let mut id = g.next_timer_id;
        while g.posix_timers.contains_key(&id) {
            id = id.wrapping_add(1);
            if id < 0 {
                id = 0;
            }
        }
        g.next_timer_id = if id == i32::MAX { 0 } else { id + 1 };
        let final_val = if use_id_as_value { id as usize } else { value };
        g.posix_timers.insert(
            id,
            PosixTimer {
                clockid,
                owner_tid: task.pid,
                frozen_thread_cpu_ns: None,
                notify,
                signo,
                value: final_val,
                target_tid,
                deadline_ns: None,
                interval_ns: 0,
                overrun: 0,
                last_overrun: 0,
                pending_signal: false,
            },
        );
        drop(g);
        mem.write(timerid_ptr, &id.to_le_bytes())?;
        Ok(0)
    }

    pub(super) fn timer_settime(
        &mut self,
        task: &mut Task,
        timerid: i32,
        flags: usize,
        new_ptr: usize,
        old_ptr: usize,
    ) -> Result<usize> {
        const TIMER_ABSTIME: usize = 1;
        if flags & !TIMER_ABSTIME != 0 || new_ptr == 0 {
            return Err(EINVAL);
        }
        let mem = task.memory.borrow();
        let mut raw = [0u8; Itimerspec::SIZE];
        mem.read(new_ptr, &mut raw)?;
        let spec = Itimerspec::from_bytes(&raw);
        let iv_total = spec.it_interval.checked_nonneg_ns().ok_or(EINVAL)?;
        let val_total = spec.it_value.checked_nonneg_ns().ok_or(EINVAL)?;
        if old_ptr != 0 {
            mem.check(old_ptr, Itimerspec::SIZE, true)?;
        }
        let owner_tid = task
            .group_signals
            .borrow()
            .posix_timers
            .get(&timerid)
            .ok_or(EINVAL)?
            .owner_tid;
        let (proc_cpu_ns, thread_cpu_ns) = self.task_cpu_clocks_ns_for_tid(task, owner_tid);
        drop(mem);
        // 读 old_value 前先刷新周期定时器，确保跨过到期点时返回下一周期剩余时间而非 0。
        let (old_rem, old_iv) = {
            let mut g = task.group_signals.borrow_mut();
            let pt = g.posix_timers.get_mut(&timerid).ok_or(EINVAL)?;
            let _ = pt.poll_fire(owner_tid, proc_cpu_ns, thread_cpu_ns);
            let old = pt.remaining_and_interval(proc_cpu_ns, thread_cpu_ns);
            pt.overrun = 0;
            pt.pending_signal = false;
            if val_total == 0 {
                pt.deadline_ns = None;
                pt.interval_ns = 0;
            } else {
                let dl = if flags & TIMER_ABSTIME != 0 {
                    val_total
                } else {
                    PosixTimer::now_ns(
                        pt.clockid,
                        proc_cpu_ns,
                        pt.effective_thread_cpu_ns(thread_cpu_ns),
                    )
                    .saturating_add(val_total)
                };
                pt.deadline_ns = Some(dl);
                pt.interval_ns = iv_total;
            }
            old
        };
        self.withdraw_posix_timer_signals(task, timerid);
        if old_ptr != 0 {
            let out = Itimerspec::from_ns(old_iv, old_rem).to_bytes();
            task.memory.borrow().write(old_ptr, &out)?;
        }
        // 若设置的绝对时间已到期，立即刷新投递（含跨线程 CLOCK_THREAD_CPUTIME_ID）。
        if owner_tid != task.pid {
            self.refresh_posix_timer_for_owner(
                task,
                timerid,
                owner_tid,
                proc_cpu_ns,
                thread_cpu_ns,
            );
        }
        let (cur_proc_ns, cur_thread_ns) = self.task_cpu_clocks_ns(task);
        let group_mask = self.group_blocked_mask(task.tgid, Some(task));
        let updates = task.update_timer(cur_proc_ns, cur_thread_ns, group_mask);
        self.dispatch_timer_updates(updates, Some(task));
        Ok(0)
    }

    pub(super) fn timer_gettime(
        &mut self,
        task: &mut Task,
        timerid: i32,
        curr_ptr: usize,
    ) -> Result<usize> {
        let (cur_proc_ns, cur_thread_ns) = self.task_cpu_clocks_ns(task);
        let group_mask = self.group_blocked_mask(task.tgid, Some(task));
        let updates = task.update_timer(cur_proc_ns, cur_thread_ns, group_mask);
        self.dispatch_timer_updates(updates, Some(task));
        let owner_tid = task
            .group_signals
            .borrow()
            .posix_timers
            .get(&timerid)
            .ok_or(EINVAL)?
            .owner_tid;
        let (proc_cpu_ns, thread_cpu_ns) = self.task_cpu_clocks_ns_for_tid(task, owner_tid);
        if owner_tid != task.pid {
            self.refresh_posix_timer_for_owner(
                task,
                timerid,
                owner_tid,
                proc_cpu_ns,
                thread_cpu_ns,
            );
        }
        let (rem, iv) = {
            let g = task.group_signals.borrow();
            let pt = g.posix_timers.get(&timerid).ok_or(EINVAL)?;
            pt.remaining_and_interval(proc_cpu_ns, thread_cpu_ns)
        };
        let out = Itimerspec::from_ns(iv, rem).to_bytes();
        task.memory.borrow().write(curr_ptr, &out)?;
        Ok(0)
    }

    pub(super) fn timer_getoverrun(&self, task: &Task, timerid: i32) -> Result<usize> {
        let g = task.group_signals.borrow();
        let pt = g.posix_timers.get(&timerid).ok_or(EINVAL)?;
        Ok(pt.last_overrun as usize)
    }

    pub(super) fn timer_delete(&mut self, task: &mut Task, timerid: i32) -> Result<usize> {
        {
            let mut g = task.group_signals.borrow_mut();
            g.posix_timers.remove(&timerid).ok_or(EINVAL)?;
        }
        self.withdraw_posix_timer_signals(task, timerid);
        Ok(0)
    }
}
