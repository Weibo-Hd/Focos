//! 单 hart System V 共享内存（shmget/shmat/shmdt/shmctl），复用共享匿名物理帧。
use super::Creds;
use super::error::*;
use super::memory::Memory;
use super::sysv_ipc::{IpcPerm, ShmInfo, ShmInfo64, Shmid64Ds, ipc_req_mode};
use crate::mm::{self, FrameTracker, PAGE_SIZE};
use alloc::{collections::BTreeMap, rc::Rc, vec::Vec};
use core::cell::RefCell;

const IPC_PRIVATE: i32 = 0;
const IPC_CREAT: usize = 0o1000;
const IPC_EXCL: usize = 0o2000;
const IPC_RMID: usize = 0;
const IPC_SET: usize = 1;
const IPC_STAT: usize = 2;
const IPC_INFO: usize = 3;
const SHM_LOCK: usize = 11;
const SHM_UNLOCK: usize = 12;
const SHM_STAT: usize = 13;
const SHM_INFO: usize = 14;
const SHM_STAT_ANY: usize = 15;
const SHM_DEST: u16 = 0o1000;
const SHM_LOCKED: u16 = 0o2000;
const SHM_RDONLY: usize = 0o10000;
const SHM_RND: usize = 0o20000;
pub const MAX_SHM_BYTES: usize = 64 * 1024 * 1024;
pub const SHMALL: usize = MAX_SHM_BYTES / PAGE_SIZE;
pub const SHMMNI: u64 = 4096;

struct ShmSegment {
    id: i32,
    perm: IpcPerm,
    size: usize,
    frames: Vec<Rc<FrameTracker>>,
    nattach: usize,
    marked_remove: bool,
    cpid: usize,
    lpid: usize,
    atime: i64,
    dtime: i64,
    ctime: i64,
    locked_uid: Option<u32>,
}

fn now_secs() -> i64 {
    let ns = super::runtime::realtime_ns().unwrap_or_else(super::runtime::monotonic_ns);
    (ns / 1_000_000_000) as i64
}

#[derive(Default)]
struct ShmInner {
    next_id: i32,
    segments: BTreeMap<i32, ShmSegment>,
}

/// 进程组间共享的 System V 共享内存表。
#[derive(Default)]
pub(super) struct ShmTable {
    inner: RefCell<ShmInner>,
}

impl ShmTable {
    pub fn shmget(
        &self,
        key: i32,
        size: usize,
        shmflg: usize,
        creds: &Creds,
        pid: usize,
    ) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        if key != IPC_PRIVATE
            && let Some(seg) = inner
                .segments
                .values()
                .find(|s| !s.marked_remove && s.perm.key == key)
        {
            if shmflg & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
                return Err(EEXIST);
            }
            let req = ipc_req_mode(shmflg);
            if req != 0 {
                seg.perm.check_perm(creds, req)?;
            }
            if size > seg.size {
                return Err(EINVAL);
            }
            return Ok(seg.id as usize);
        }
        if key != IPC_PRIVATE && shmflg & IPC_CREAT == 0 {
            return Err(ENOENT);
        }
        if size == 0 || size > MAX_SHM_BYTES {
            return Err(EINVAL);
        }
        if inner.segments.len() >= SHMMNI as usize {
            return Err(ENOSPC);
        }
        let pages = size.div_ceil(PAGE_SIZE);
        let total_pages: usize = inner.segments.values().map(|s| s.frames.len()).sum();
        if total_pages.saturating_add(pages) > SHMALL {
            return Err(ENOSPC);
        }
        if pages > mm::available_frames() {
            return Err(ENOMEM);
        }
        let mut frames = Vec::new();
        frames.try_reserve_exact(pages).map_err(|_| ENOMEM)?;
        for _ in 0..pages {
            frames.push(Rc::new(mm::alloc_frame().ok_or(ENOMEM)?));
        }
        inner.next_id = inner.next_id.checked_add(1).ok_or(ENOSPC)?;
        let id = inner.next_id;
        inner.segments.insert(
            id,
            ShmSegment {
                id,
                perm: IpcPerm {
                    key,
                    uid: creds.euid,
                    gid: creds.egid,
                    cuid: creds.euid,
                    cgid: creds.egid,
                    mode: (shmflg & 0o777) as u16,
                    seq: (id as u16) & 0x7fff,
                },
                size,
                frames,
                nattach: 0,
                marked_remove: false,
                cpid: pid,
                lpid: 0,
                atime: 0,
                dtime: 0,
                ctime: now_secs(),
                locked_uid: None,
            },
        );
        Ok(id as usize)
    }

    pub fn shmat(
        &self,
        memory: &mut Memory,
        shmid: i32,
        shmaddr: usize,
        shmflg: usize,
        creds: &Creds,
        pid: usize,
    ) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
        let writable = shmflg & SHM_RDONLY == 0;
        seg.perm
            .check_perm(creds, if writable { 0o6 } else { 0o4 })?;
        let addr_hint = if shmaddr != 0 {
            if shmflg & SHM_RND != 0 {
                shmaddr & !(PAGE_SIZE - 1)
            } else if !shmaddr.is_multiple_of(PAGE_SIZE) {
                return Err(EINVAL);
            } else {
                shmaddr
            }
        } else {
            0
        };
        let start = memory
            .map_shared_frames(addr_hint, shmaddr != 0, writable, &seg.frames)
            .map_err(|e| if e == EEXIST { EINVAL } else { e })?;
        memory.record_shm_attach(start, seg.frames.len() * PAGE_SIZE, shmid);
        seg.nattach = seg.nattach.saturating_add(1);
        seg.lpid = pid;
        seg.atime = now_secs();
        Ok(start)
    }

    pub fn shmdt(&self, memory: &mut Memory, shmaddr: usize, pid: usize) -> Result<()> {
        let Some((ranges, shmid)) = memory.take_shm_attach(shmaddr) else {
            return Err(EINVAL);
        };
        memory.unmap_shm_ranges(&ranges);
        let extra = memory.take_detached_shm();
        self.release_ids(&extra, pid);
        let mut inner = self.inner.borrow_mut();
        let remove = if let Some(seg) = inner.segments.get_mut(&shmid) {
            seg.nattach = seg.nattach.saturating_sub(1);
            seg.lpid = pid;
            seg.dtime = now_secs();
            seg.marked_remove && seg.nattach == 0
        } else {
            false
        };
        if remove {
            inner.segments.remove(&shmid);
        }
        Ok(())
    }

    pub fn shmctl(
        &self,
        memory: &Memory,
        shmid: i32,
        cmd: usize,
        buf: usize,
        creds: &Creds,
        memlock_limit: usize,
    ) -> Result<usize> {
        if shmid < 0 {
            return Err(EINVAL);
        }
        let mut inner = self.inner.borrow_mut();
        let cmd = (cmd as u32) as usize;
        match cmd {
            IPC_RMID => {
                let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
                if !seg.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                seg.marked_remove = true;
                seg.perm.mode |= SHM_DEST;
                seg.perm.key = IPC_PRIVATE;
                if seg.nattach == 0 {
                    inner.segments.remove(&shmid);
                }
                Ok(0)
            }
            IPC_STAT => {
                let seg = inner.segments.get(&shmid).ok_or(EINVAL)?;
                seg.perm.check_perm(creds, 0o4)?;
                Self::write_shmid_ds(memory, buf, seg)?;
                Ok(0)
            }
            SHM_STAT | SHM_STAT_ANY => {
                let idx = usize::try_from(shmid).map_err(|_| EINVAL)?;
                let seg = inner.segments.values().nth(idx).ok_or(EINVAL)?;
                if cmd == SHM_STAT {
                    seg.perm.check_perm(creds, 0o4)?;
                }
                Self::write_shmid_ds(memory, buf, seg)?;
                Ok(seg.id as usize)
            }
            IPC_INFO => {
                let info = ShmInfo64 {
                    shmmax: MAX_SHM_BYTES as u64,
                    shmmin: 1,
                    shmmni: SHMMNI,
                    shmseg: SHMMNI,
                    shmall: SHMALL as u64,
                    ..ShmInfo64::default()
                };
                memory.write(buf, &info.to_bytes())?;
                Ok(inner.segments.len().saturating_sub(1))
            }
            SHM_INFO => {
                let used_ids = inner.segments.len() as i32;
                let tot_pages: u64 = inner.segments.values().map(|s| s.frames.len() as u64).sum();
                let info = ShmInfo {
                    used_ids,
                    shm_tot: tot_pages,
                    shm_rss: tot_pages,
                    ..ShmInfo::default()
                };
                memory.write(buf, &info.to_bytes())?;
                Ok(inner.segments.len().saturating_sub(1))
            }
            SHM_LOCK => {
                let already_locked_bytes: usize = inner
                    .segments
                    .values()
                    .filter(|s| s.locked_uid == Some(creds.uid))
                    .map(|s| s.frames.len().saturating_mul(PAGE_SIZE))
                    .fold(0usize, usize::saturating_add);
                let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
                if !seg.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                if creds.euid != 0 && memlock_limit == 0 {
                    return Err(EPERM);
                }
                if seg.perm.mode & SHM_LOCKED != 0 {
                    return Ok(0);
                }
                if creds.euid != 0 {
                    let bytes = seg.frames.len().saturating_mul(PAGE_SIZE);
                    if already_locked_bytes.saturating_add(bytes) > memlock_limit {
                        return Err(ENOMEM);
                    }
                }
                seg.perm.mode |= SHM_LOCKED;
                seg.locked_uid = (creds.euid != 0).then_some(creds.uid);
                Ok(0)
            }
            SHM_UNLOCK => {
                let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
                if !seg.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                seg.perm.mode &= !SHM_LOCKED;
                seg.locked_uid = None;
                Ok(0)
            }
            IPC_SET => {
                let mut raw = [0u8; Shmid64Ds::SIZE];
                memory.read(buf, &mut raw)?;
                let ds = Shmid64Ds::from_bytes(&raw);
                let seg = inner.segments.get_mut(&shmid).ok_or(EINVAL)?;
                if !seg.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                if ds.shm_perm.uid == u32::MAX || ds.shm_perm.gid == u32::MAX {
                    return Err(EINVAL);
                }
                seg.perm.uid = ds.shm_perm.uid;
                seg.perm.gid = ds.shm_perm.gid;
                let mode = ds.shm_perm.mode as u16;
                seg.perm.mode = (seg.perm.mode & !0o777) | (mode & 0o777);
                seg.ctime = now_secs();
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }

    fn write_shmid_ds(memory: &Memory, buf: usize, seg: &ShmSegment) -> Result<()> {
        let ds = Shmid64Ds {
            shm_perm: seg.perm.to_abi(),
            shm_segsz: seg.size as u64,
            shm_atime: seg.atime,
            shm_dtime: seg.dtime,
            shm_ctime: seg.ctime,
            shm_cpid: seg.cpid as i32,
            shm_lpid: seg.lpid as i32,
            shm_nattch: seg.nattach as u64,
            ..Shmid64Ds::default()
        };
        memory.write(buf, &ds.to_bytes())
    }

    pub fn on_fork(&self, memory: &Memory, pid: usize) {
        let mut inner = self.inner.borrow_mut();
        let mut now = None;
        for shmid in memory.shm_attached_ids() {
            if let Some(seg) = inner.segments.get_mut(&shmid) {
                seg.nattach = seg.nattach.saturating_add(1);
                seg.lpid = pid;
                seg.atime = *now.get_or_insert_with(now_secs);
            }
        }
    }

    pub fn release_ids(&self, shmids: &[i32], pid: usize) {
        if shmids.is_empty() {
            return;
        }
        let mut inner = self.inner.borrow_mut();
        let now = now_secs();
        for &shmid in shmids {
            let remove = if let Some(seg) = inner.segments.get_mut(&shmid) {
                seg.nattach = seg.nattach.saturating_sub(1);
                seg.lpid = pid;
                seg.dtime = now;
                seg.marked_remove && seg.nattach == 0
            } else {
                false
            };
            if remove {
                inner.segments.remove(&shmid);
            }
        }
    }

    pub fn detach_all(&self, memory: &mut Memory, pid: usize) {
        let mut shmids = memory.take_detached_shm();
        shmids.extend(memory.drain_shm_attachments());
        self.release_ids(&shmids, pid);
    }

    pub fn clear_all(&self) {
        self.inner.borrow_mut().segments.clear();
    }
}
