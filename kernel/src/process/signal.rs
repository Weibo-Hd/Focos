//! 单核进程信号、实时定时器和可中断等待。用户信号帧布局由 HAL 提供。
use super::{
    Action, Pending, Scheduler, Task, Wait,
    abi::{self, nr},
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
    value: usize,
}

impl Info {
    pub fn kernel(sig: usize) -> Self {
        Self {
            sig,
            code: 128,
            sender: 0,
            value: 0,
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
            value: value as usize,
        }
    }
    pub fn fault(sig: usize, address: usize) -> Self {
        Self {
            sig,
            code: 1,
            sender: 0,
            value: address,
        }
    }
    fn encode(self) -> [u8; 128] {
        let mut buf = [0; 128];
        buf[..4].copy_from_slice(&(self.sig as i32).to_le_bytes());
        buf[8..12].copy_from_slice(&self.code.to_le_bytes());
        if matches!(self.sig, 4 | 5 | 7 | 8 | 11) && self.code > 0 {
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
    bits: u64,
}
impl Signals {
    fn mask(&self) -> u64 {
        self.bits
    }
    fn push(&mut self, info: Info) -> Result<()> {
        if info.sig < 32 {
            self.standard.entry(info.sig).or_insert(info);
        } else {
            if self.realtime.len() >= 1024 {
                return Err(EAGAIN);
            }
            self.realtime.try_reserve(1).map_err(|_| EAGAIN)?;
            self.realtime.push_back(info);
        }
        self.bits |= bit(info.sig);
        Ok(())
    }
    fn pop(&mut self, sig: usize) -> Option<Info> {
        let result = if sig < 32 {
            self.standard.remove(&sig)
        } else {
            let at = self.realtime.iter().position(|i| i.sig == sig)?;
            self.realtime.remove(at)
        };
        if sig < 32 || !self.realtime.iter().any(|i| i.sig == sig) {
            self.bits &= !bit(sig);
        }
        result
    }
    fn discard(&mut self, sig: usize) {
        self.standard.remove(&sig);
        if sig >= 32 {
            self.realtime.retain(|i| i.sig != sig);
        }
        self.bits &= !bit(sig);
    }
}

#[derive(Clone, Copy, Default)]
struct IntervalTimer {
    deadline: Option<u64>,
    interval: u64,
}

#[derive(Default)]
pub(super) struct GroupSignals {
    pending: Signals,
    timers: [IntervalTimer; 3],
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
        self.pending.discard(sig);
        if self.claimed.is_some_and(|info| info.sig == sig) {
            self.claimed = None;
        }
        self.group_signals.borrow_mut().pending.discard(sig);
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
        if !self.ignores(info.sig) || self.signal_mask & bit(info.sig) != 0 {
            self.pending.push(info)?;
        }
        Ok(())
    }
    pub(super) fn queue_group_signal(&self, info: Info) -> Result<()> {
        let mut group = self.group_signals.borrow_mut();
        if !self.ignores(info.sig) || self.signal_mask & bit(info.sig) != 0 {
            group.pending.push(info)?;
        }
        Ok(())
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
    fn take_signal(&mut self, sig: usize) -> Option<Info> {
        if self.claimed.is_some_and(|info| info.sig == sig) {
            return self.claimed.take();
        }
        self.pending
            .pop(sig)
            .or_else(|| self.group_signals.borrow_mut().pending.pop(sig))
    }
    pub(super) fn timer_deadline(&self) -> Option<u64> {
        self.group_signals
            .borrow()
            .timers
            .iter()
            .filter_map(|t| t.deadline)
            .min()
    }
    pub(super) fn update_timer(&mut self) {
        const TIMER_SIGS: [usize; 3] = [14, 26, 27]; // SIGALRM, SIGVTALRM, SIGPROF
        let now = hal::read_time();
        let mut fired = [false; 3];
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
        }
        for (hit, sig) in fired.into_iter().zip(TIMER_SIGS) {
            if hit {
                let _ = self.queue_group_signal(Info::kernel(sig));
            }
        }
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
            Wait::Pending(Pending::Poll(p)) => {
                if let Err(error) = p.interrupt(self, hz) {
                    self.finish(-error);
                    return;
                }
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
}
