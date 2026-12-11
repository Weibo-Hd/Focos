//! 单 hart System V 消息队列（msgget/msgsnd/msgrcv/msgctl）与信号量（semget/semop/semtimedop/semctl），
//! 并为共享内存提供统一的 RV64 Linux UAPI 结构体与权限校验。

use super::Creds;
use super::error::*;
use super::memory::Memory;
use alloc::{
    collections::{BTreeMap, VecDeque},
    vec,
    vec::Vec,
};
use core::cell::RefCell;

const IPC_PRIVATE: i32 = 0;
const IPC_CREAT: usize = 0o1000;
const IPC_EXCL: usize = 0o2000;
const IPC_NOWAIT: usize = 0o4000;
const IPC_RMID: usize = 0;
const IPC_SET: usize = 1;
const IPC_STAT: usize = 2;
const IPC_INFO: usize = 3;

const MSG_NOERROR: usize = 0o10000;
const MSG_EXCEPT: usize = 0o20000;
const MSG_COPY: usize = 0o40000;
const MSG_STAT: usize = 11;
const MSG_INFO: usize = 12;
const MSG_STAT_ANY: usize = 13;

const MSGMAX: usize = 8192;
const MSGMNB: usize = 16384;
const MSGMNI: usize = 1024;

const SEM_UNDO: i16 = 0x1000;
const SEM_GETPID: usize = 11;
const SEM_GETVAL: usize = 12;
const SEM_GETALL: usize = 13;
const SEM_GETNCNT: usize = 14;
const SEM_GETZCNT: usize = 15;
const SEM_SETVAL: usize = 16;
const SEM_SETALL: usize = 17;
const SEM_STAT: usize = 18;
const SEM_INFO: usize = 19;
const SEM_STAT_ANY: usize = 20;

const SEMVMX: i32 = 32767;
const SEMMSL: usize = 250;
const SEMMNI: usize = 1024;
const SEMMNS: usize = 32000;
const SEMOPM: usize = 500;

fn now_secs() -> i64 {
    let ns = super::runtime::realtime_ns().unwrap_or_else(super::runtime::monotonic_ns);
    (ns / 1_000_000_000) as i64
}

/// 按 Linux `ipcperms()` 规则提取 `msgget`/`semget`/`shmget` 请求的权限位（含 `0o111`）。
pub(super) fn ipc_req_mode(flg: usize) -> u16 {
    (((flg & 0o700) >> 6) | ((flg & 0o070) >> 3) | (flg & 0o007)) as u16
}

/// RV64 Linux `struct ipc64_perm`（`include/uapi/asm-generic/ipcbuf.h`，48 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Ipc64Perm {
    pub key: i32,
    pub uid: u32,
    pub gid: u32,
    pub cuid: u32,
    pub cgid: u32,
    pub mode: u32,
    pub seq: u16,
    pub _pad2: u16,
    pub _pad3: u32,
    pub _unused1: u64,
    pub _unused2: u64,
}
const _: () = assert!(core::mem::size_of::<Ipc64Perm>() == 48);
const _: () = assert!(core::mem::offset_of!(Ipc64Perm, key) == 0);
const _: () = assert!(core::mem::offset_of!(Ipc64Perm, uid) == 4);
const _: () = assert!(core::mem::offset_of!(Ipc64Perm, gid) == 8);
const _: () = assert!(core::mem::offset_of!(Ipc64Perm, cuid) == 12);
const _: () = assert!(core::mem::offset_of!(Ipc64Perm, cgid) == 16);
const _: () = assert!(core::mem::offset_of!(Ipc64Perm, mode) == 20);
const _: () = assert!(core::mem::offset_of!(Ipc64Perm, seq) == 24);
const _: () = assert!(core::mem::offset_of!(Ipc64Perm, _unused1) == 32);
const _: () = assert!(core::mem::offset_of!(Ipc64Perm, _unused2) == 40);

impl Ipc64Perm {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.key.to_le_bytes());
        out[4..8].copy_from_slice(&self.uid.to_le_bytes());
        out[8..12].copy_from_slice(&self.gid.to_le_bytes());
        out[12..16].copy_from_slice(&self.cuid.to_le_bytes());
        out[16..20].copy_from_slice(&self.cgid.to_le_bytes());
        out[20..24].copy_from_slice(&self.mode.to_le_bytes());
        out[24..26].copy_from_slice(&self.seq.to_le_bytes());
        out[26..28].copy_from_slice(&self._pad2.to_le_bytes());
        out[28..32].copy_from_slice(&self._pad3.to_le_bytes());
        out[32..40].copy_from_slice(&self._unused1.to_le_bytes());
        out[40..48].copy_from_slice(&self._unused2.to_le_bytes());
        out
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            key: i32::from_le_bytes(raw[0..4].try_into().unwrap()),
            uid: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            gid: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            cuid: u32::from_le_bytes(raw[12..16].try_into().unwrap()),
            cgid: u32::from_le_bytes(raw[16..20].try_into().unwrap()),
            mode: u32::from_le_bytes(raw[20..24].try_into().unwrap()),
            seq: u16::from_le_bytes(raw[24..26].try_into().unwrap()),
            _pad2: u16::from_le_bytes(raw[26..28].try_into().unwrap()),
            _pad3: u32::from_le_bytes(raw[28..32].try_into().unwrap()),
            _unused1: u64::from_le_bytes(raw[32..40].try_into().unwrap()),
            _unused2: u64::from_le_bytes(raw[40..48].try_into().unwrap()),
        }
    }
}

/// RV64 Linux `struct msqid64_ds`（`include/uapi/asm-generic/msgbuf.h`，120 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Msqid64Ds {
    pub msg_perm: Ipc64Perm,
    pub msg_stime: i64,
    pub msg_rtime: i64,
    pub msg_ctime: i64,
    pub msg_cbytes: u64,
    pub msg_qnum: u64,
    pub msg_qbytes: u64,
    pub msg_lspid: i32,
    pub msg_lrpid: i32,
    pub _unused4: u64,
    pub _unused5: u64,
}
const _: () = assert!(core::mem::size_of::<Msqid64Ds>() == 120);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, msg_perm) == 0);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, msg_stime) == 48);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, msg_rtime) == 56);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, msg_ctime) == 64);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, msg_cbytes) == 72);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, msg_qnum) == 80);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, msg_qbytes) == 88);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, msg_lspid) == 96);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, msg_lrpid) == 100);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, _unused4) == 104);
const _: () = assert!(core::mem::offset_of!(Msqid64Ds, _unused5) == 112);

impl Msqid64Ds {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..48].copy_from_slice(&self.msg_perm.to_bytes());
        out[48..56].copy_from_slice(&self.msg_stime.to_le_bytes());
        out[56..64].copy_from_slice(&self.msg_rtime.to_le_bytes());
        out[64..72].copy_from_slice(&self.msg_ctime.to_le_bytes());
        out[72..80].copy_from_slice(&self.msg_cbytes.to_le_bytes());
        out[80..88].copy_from_slice(&self.msg_qnum.to_le_bytes());
        out[88..96].copy_from_slice(&self.msg_qbytes.to_le_bytes());
        out[96..100].copy_from_slice(&self.msg_lspid.to_le_bytes());
        out[100..104].copy_from_slice(&self.msg_lrpid.to_le_bytes());
        out[104..112].copy_from_slice(&self._unused4.to_le_bytes());
        out[112..120].copy_from_slice(&self._unused5.to_le_bytes());
        out
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            msg_perm: Ipc64Perm::from_bytes(raw[0..48].try_into().unwrap()),
            msg_stime: i64::from_le_bytes(raw[48..56].try_into().unwrap()),
            msg_rtime: i64::from_le_bytes(raw[56..64].try_into().unwrap()),
            msg_ctime: i64::from_le_bytes(raw[64..72].try_into().unwrap()),
            msg_cbytes: u64::from_le_bytes(raw[72..80].try_into().unwrap()),
            msg_qnum: u64::from_le_bytes(raw[80..88].try_into().unwrap()),
            msg_qbytes: u64::from_le_bytes(raw[88..96].try_into().unwrap()),
            msg_lspid: i32::from_le_bytes(raw[96..100].try_into().unwrap()),
            msg_lrpid: i32::from_le_bytes(raw[100..104].try_into().unwrap()),
            _unused4: u64::from_le_bytes(raw[104..112].try_into().unwrap()),
            _unused5: u64::from_le_bytes(raw[112..120].try_into().unwrap()),
        }
    }
}

/// RV64 Linux `struct semid64_ds`（`include/uapi/asm-generic/sembuf.h`，88 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Semid64Ds {
    pub sem_perm: Ipc64Perm,
    pub sem_otime: i64,
    pub sem_ctime: i64,
    pub sem_nsems: u64,
    pub _unused3: u64,
    pub _unused4: u64,
}
const _: () = assert!(core::mem::size_of::<Semid64Ds>() == 88);
const _: () = assert!(core::mem::offset_of!(Semid64Ds, sem_perm) == 0);
const _: () = assert!(core::mem::offset_of!(Semid64Ds, sem_otime) == 48);
const _: () = assert!(core::mem::offset_of!(Semid64Ds, sem_ctime) == 56);
const _: () = assert!(core::mem::offset_of!(Semid64Ds, sem_nsems) == 64);
const _: () = assert!(core::mem::offset_of!(Semid64Ds, _unused3) == 72);
const _: () = assert!(core::mem::offset_of!(Semid64Ds, _unused4) == 80);

impl Semid64Ds {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..48].copy_from_slice(&self.sem_perm.to_bytes());
        out[48..56].copy_from_slice(&self.sem_otime.to_le_bytes());
        out[56..64].copy_from_slice(&self.sem_ctime.to_le_bytes());
        out[64..72].copy_from_slice(&self.sem_nsems.to_le_bytes());
        out[72..80].copy_from_slice(&self._unused3.to_le_bytes());
        out[80..88].copy_from_slice(&self._unused4.to_le_bytes());
        out
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            sem_perm: Ipc64Perm::from_bytes(raw[0..48].try_into().unwrap()),
            sem_otime: i64::from_le_bytes(raw[48..56].try_into().unwrap()),
            sem_ctime: i64::from_le_bytes(raw[56..64].try_into().unwrap()),
            sem_nsems: u64::from_le_bytes(raw[64..72].try_into().unwrap()),
            _unused3: u64::from_le_bytes(raw[72..80].try_into().unwrap()),
            _unused4: u64::from_le_bytes(raw[80..88].try_into().unwrap()),
        }
    }
}

/// RV64 Linux `struct shmid64_ds`（`include/uapi/asm-generic/shmbuf.h`，112 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Shmid64Ds {
    pub shm_perm: Ipc64Perm,
    pub shm_segsz: u64,
    pub shm_atime: i64,
    pub shm_dtime: i64,
    pub shm_ctime: i64,
    pub shm_cpid: i32,
    pub shm_lpid: i32,
    pub shm_nattch: u64,
    pub _unused4: u64,
    pub _unused5: u64,
}
const _: () = assert!(core::mem::size_of::<Shmid64Ds>() == 112);
const _: () = assert!(core::mem::offset_of!(Shmid64Ds, shm_perm) == 0);
const _: () = assert!(core::mem::offset_of!(Shmid64Ds, shm_segsz) == 48);
const _: () = assert!(core::mem::offset_of!(Shmid64Ds, shm_atime) == 56);
const _: () = assert!(core::mem::offset_of!(Shmid64Ds, shm_dtime) == 64);
const _: () = assert!(core::mem::offset_of!(Shmid64Ds, shm_ctime) == 72);
const _: () = assert!(core::mem::offset_of!(Shmid64Ds, shm_cpid) == 80);
const _: () = assert!(core::mem::offset_of!(Shmid64Ds, shm_lpid) == 84);
const _: () = assert!(core::mem::offset_of!(Shmid64Ds, shm_nattch) == 88);
const _: () = assert!(core::mem::offset_of!(Shmid64Ds, _unused4) == 96);
const _: () = assert!(core::mem::offset_of!(Shmid64Ds, _unused5) == 104);

impl Shmid64Ds {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..48].copy_from_slice(&self.shm_perm.to_bytes());
        out[48..56].copy_from_slice(&self.shm_segsz.to_le_bytes());
        out[56..64].copy_from_slice(&self.shm_atime.to_le_bytes());
        out[64..72].copy_from_slice(&self.shm_dtime.to_le_bytes());
        out[72..80].copy_from_slice(&self.shm_ctime.to_le_bytes());
        out[80..84].copy_from_slice(&self.shm_cpid.to_le_bytes());
        out[84..88].copy_from_slice(&self.shm_lpid.to_le_bytes());
        out[88..96].copy_from_slice(&self.shm_nattch.to_le_bytes());
        out[96..104].copy_from_slice(&self._unused4.to_le_bytes());
        out[104..112].copy_from_slice(&self._unused5.to_le_bytes());
        out
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            shm_perm: Ipc64Perm::from_bytes(raw[0..48].try_into().unwrap()),
            shm_segsz: u64::from_le_bytes(raw[48..56].try_into().unwrap()),
            shm_atime: i64::from_le_bytes(raw[56..64].try_into().unwrap()),
            shm_dtime: i64::from_le_bytes(raw[64..72].try_into().unwrap()),
            shm_ctime: i64::from_le_bytes(raw[72..80].try_into().unwrap()),
            shm_cpid: i32::from_le_bytes(raw[80..84].try_into().unwrap()),
            shm_lpid: i32::from_le_bytes(raw[84..88].try_into().unwrap()),
            shm_nattch: u64::from_le_bytes(raw[88..96].try_into().unwrap()),
            _unused4: u64::from_le_bytes(raw[96..104].try_into().unwrap()),
            _unused5: u64::from_le_bytes(raw[104..112].try_into().unwrap()),
        }
    }
}

/// RV64 Linux `struct shminfo64`（`include/uapi/asm-generic/shmbuf.h`，72 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct ShmInfo64 {
    pub shmmax: u64,
    pub shmmin: u64,
    pub shmmni: u64,
    pub shmseg: u64,
    pub shmall: u64,
    pub _unused1: u64,
    pub _unused2: u64,
    pub _unused3: u64,
    pub _unused4: u64,
}
const _: () = assert!(core::mem::size_of::<ShmInfo64>() == 72);
const _: () = assert!(core::mem::offset_of!(ShmInfo64, shmmax) == 0);
const _: () = assert!(core::mem::offset_of!(ShmInfo64, shmmin) == 8);
const _: () = assert!(core::mem::offset_of!(ShmInfo64, shmmni) == 16);
const _: () = assert!(core::mem::offset_of!(ShmInfo64, shmseg) == 24);
const _: () = assert!(core::mem::offset_of!(ShmInfo64, shmall) == 32);
const _: () = assert!(core::mem::offset_of!(ShmInfo64, _unused4) == 64);

impl ShmInfo64 {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.shmmax.to_le_bytes());
        out[8..16].copy_from_slice(&self.shmmin.to_le_bytes());
        out[16..24].copy_from_slice(&self.shmmni.to_le_bytes());
        out[24..32].copy_from_slice(&self.shmseg.to_le_bytes());
        out[32..40].copy_from_slice(&self.shmall.to_le_bytes());
        out[40..48].copy_from_slice(&self._unused1.to_le_bytes());
        out[48..56].copy_from_slice(&self._unused2.to_le_bytes());
        out[56..64].copy_from_slice(&self._unused3.to_le_bytes());
        out[64..72].copy_from_slice(&self._unused4.to_le_bytes());
        out
    }
}

/// RV64 Linux `struct shm_info`（`include/uapi/linux/shm.h`，48 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct ShmInfo {
    pub used_ids: i32,
    pub _pad: u32,
    pub shm_tot: u64,
    pub shm_rss: u64,
    pub shm_swp: u64,
    pub swap_attempts: u64,
    pub swap_successes: u64,
}
const _: () = assert!(core::mem::size_of::<ShmInfo>() == 48);
const _: () = assert!(core::mem::offset_of!(ShmInfo, used_ids) == 0);
const _: () = assert!(core::mem::offset_of!(ShmInfo, shm_tot) == 8);
const _: () = assert!(core::mem::offset_of!(ShmInfo, shm_rss) == 16);
const _: () = assert!(core::mem::offset_of!(ShmInfo, shm_swp) == 24);
const _: () = assert!(core::mem::offset_of!(ShmInfo, swap_attempts) == 32);
const _: () = assert!(core::mem::offset_of!(ShmInfo, swap_successes) == 40);

impl ShmInfo {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.used_ids.to_le_bytes());
        out[4..8].copy_from_slice(&self._pad.to_le_bytes());
        out[8..16].copy_from_slice(&self.shm_tot.to_le_bytes());
        out[16..24].copy_from_slice(&self.shm_rss.to_le_bytes());
        out[24..32].copy_from_slice(&self.shm_swp.to_le_bytes());
        out[32..40].copy_from_slice(&self.swap_attempts.to_le_bytes());
        out[40..48].copy_from_slice(&self.swap_successes.to_le_bytes());
        out
    }
}

/// RV64 Linux `struct msginfo`（`include/uapi/linux/msg.h`，32 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct MsgInfo {
    pub msgpool: i32,
    pub msgmap: i32,
    pub msgmax: i32,
    pub msgmnb: i32,
    pub msgmni: i32,
    pub msgssz: i32,
    pub msgtql: i32,
    pub msgseg: u16,
    pub _pad: u16,
}
const _: () = assert!(core::mem::size_of::<MsgInfo>() == 32);
const _: () = assert!(core::mem::offset_of!(MsgInfo, msgpool) == 0);
const _: () = assert!(core::mem::offset_of!(MsgInfo, msgmap) == 4);
const _: () = assert!(core::mem::offset_of!(MsgInfo, msgmax) == 8);
const _: () = assert!(core::mem::offset_of!(MsgInfo, msgmnb) == 12);
const _: () = assert!(core::mem::offset_of!(MsgInfo, msgmni) == 16);
const _: () = assert!(core::mem::offset_of!(MsgInfo, msgssz) == 20);
const _: () = assert!(core::mem::offset_of!(MsgInfo, msgtql) == 24);
const _: () = assert!(core::mem::offset_of!(MsgInfo, msgseg) == 28);

impl MsgInfo {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.msgpool.to_le_bytes());
        out[4..8].copy_from_slice(&self.msgmap.to_le_bytes());
        out[8..12].copy_from_slice(&self.msgmax.to_le_bytes());
        out[12..16].copy_from_slice(&self.msgmnb.to_le_bytes());
        out[16..20].copy_from_slice(&self.msgmni.to_le_bytes());
        out[20..24].copy_from_slice(&self.msgssz.to_le_bytes());
        out[24..28].copy_from_slice(&self.msgtql.to_le_bytes());
        out[28..30].copy_from_slice(&self.msgseg.to_le_bytes());
        out[30..32].copy_from_slice(&self._pad.to_le_bytes());
        out
    }
}

/// RV64 Linux `struct seminfo`（`include/uapi/linux/sem.h`，40 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct SemInfo {
    pub semmap: i32,
    pub semmni: i32,
    pub semmns: i32,
    pub semmnu: i32,
    pub semmsl: i32,
    pub semopm: i32,
    pub semume: i32,
    pub semusz: i32,
    pub semvmx: i32,
    pub semaem: i32,
}
const _: () = assert!(core::mem::size_of::<SemInfo>() == 40);
const _: () = assert!(core::mem::offset_of!(SemInfo, semmap) == 0);
const _: () = assert!(core::mem::offset_of!(SemInfo, semmni) == 4);
const _: () = assert!(core::mem::offset_of!(SemInfo, semmns) == 8);
const _: () = assert!(core::mem::offset_of!(SemInfo, semmnu) == 12);
const _: () = assert!(core::mem::offset_of!(SemInfo, semmsl) == 16);
const _: () = assert!(core::mem::offset_of!(SemInfo, semopm) == 20);
const _: () = assert!(core::mem::offset_of!(SemInfo, semume) == 24);
const _: () = assert!(core::mem::offset_of!(SemInfo, semusz) == 28);
const _: () = assert!(core::mem::offset_of!(SemInfo, semvmx) == 32);
const _: () = assert!(core::mem::offset_of!(SemInfo, semaem) == 36);

impl SemInfo {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.semmap.to_le_bytes());
        out[4..8].copy_from_slice(&self.semmni.to_le_bytes());
        out[8..12].copy_from_slice(&self.semmns.to_le_bytes());
        out[12..16].copy_from_slice(&self.semmnu.to_le_bytes());
        out[16..20].copy_from_slice(&self.semmsl.to_le_bytes());
        out[20..24].copy_from_slice(&self.semopm.to_le_bytes());
        out[24..28].copy_from_slice(&self.semume.to_le_bytes());
        out[28..32].copy_from_slice(&self.semusz.to_le_bytes());
        out[32..36].copy_from_slice(&self.semvmx.to_le_bytes());
        out[36..40].copy_from_slice(&self.semaem.to_le_bytes());
        out
    }
}

/// RV64 Linux `struct sembuf`（`include/uapi/linux/sem.h`，6 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct SemBuf {
    pub sem_num: u16,
    pub sem_op: i16,
    pub sem_flg: i16,
}
const _: () = assert!(core::mem::size_of::<SemBuf>() == 6);
const _: () = assert!(core::mem::offset_of!(SemBuf, sem_num) == 0);
const _: () = assert!(core::mem::offset_of!(SemBuf, sem_op) == 2);
const _: () = assert!(core::mem::offset_of!(SemBuf, sem_flg) == 4);

impl SemBuf {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        Self {
            sem_num: u16::from_le_bytes([raw[0], raw[1]]),
            sem_op: i16::from_le_bytes([raw[2], raw[3]]),
            sem_flg: i16::from_le_bytes([raw[4], raw[5]]),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct IpcPerm {
    pub key: i32,
    pub uid: u32,
    pub gid: u32,
    pub cuid: u32,
    pub cgid: u32,
    pub mode: u16,
    pub seq: u16,
}

impl IpcPerm {
    pub fn to_abi(self) -> Ipc64Perm {
        Ipc64Perm {
            key: self.key,
            uid: self.uid,
            gid: self.gid,
            cuid: self.cuid,
            cgid: self.cgid,
            mode: u32::from(self.mode),
            seq: self.seq,
            ..Ipc64Perm::default()
        }
    }

    pub fn check_perm(&self, creds: &Creds, req_bits: u16) -> Result<()> {
        if creds.euid == 0 {
            return Ok(());
        }
        let shift = if creds.euid == self.uid || creds.euid == self.cuid {
            6
        } else if creds.in_group(self.gid) || creds.in_group(self.cgid) {
            3
        } else {
            0
        };
        if ((self.mode >> shift) & req_bits) == req_bits {
            Ok(())
        } else {
            Err(EACCES)
        }
    }

    pub fn is_owner(&self, euid: u32) -> bool {
        euid == 0 || euid == self.uid || euid == self.cuid
    }
}

struct MsgEntry {
    mtype: i64,
    data: Vec<u8>,
}

struct MsgQueue {
    id: i32,
    perm: IpcPerm,
    stime: i64,
    rtime: i64,
    ctime: i64,
    cbytes: usize,
    qbytes: usize,
    lspid: i32,
    lrpid: i32,
    messages: VecDeque<MsgEntry>,
}

impl MsgQueue {
    fn to_ds(&self) -> Msqid64Ds {
        Msqid64Ds {
            msg_perm: self.perm.to_abi(),
            msg_stime: self.stime,
            msg_rtime: self.rtime,
            msg_ctime: self.ctime,
            msg_cbytes: self.cbytes as u64,
            msg_qnum: self.messages.len() as u64,
            msg_qbytes: self.qbytes as u64,
            msg_lspid: self.lspid,
            msg_lrpid: self.lrpid,
            ..Msqid64Ds::default()
        }
    }

    fn find_msg_index(&self, msgtyp: i64, msgflg: usize) -> Option<usize> {
        if msgtyp == 0 {
            return (!self.messages.is_empty()).then_some(0);
        }
        if msgtyp > 0 {
            let except = msgflg & MSG_EXCEPT != 0;
            return self.messages.iter().position(|m| {
                if except {
                    m.mtype != msgtyp
                } else {
                    m.mtype == msgtyp
                }
            });
        }
        let limit = msgtyp.saturating_abs();
        let mut best: Option<(usize, i64)> = None;
        for (idx, m) in self.messages.iter().enumerate() {
            if m.mtype <= limit && best.is_none_or(|(_, bt)| m.mtype < bt) {
                best = Some((idx, m.mtype));
            }
        }
        best.map(|(idx, _)| idx)
    }
}

#[derive(Clone, Copy, Default)]
struct SemEntry {
    val: i32,
    pid: i32,
}

struct SemSet {
    id: i32,
    perm: IpcPerm,
    otime: i64,
    ctime: i64,
    sems: Vec<SemEntry>,
    /// 按共享撤销列表 ID（随 `CLONE_SYSVSEM` 引用计数共享）记录每个信号量的 `SEM_UNDO` 累计调整值。
    undo: BTreeMap<usize, Vec<i32>>,
}

impl SemSet {
    fn to_ds(&self) -> Semid64Ds {
        Semid64Ds {
            sem_perm: self.perm.to_abi(),
            sem_otime: self.otime,
            sem_ctime: self.ctime,
            sem_nsems: self.sems.len() as u64,
            ..Semid64Ds::default()
        }
    }
}

/// 单次 `try_semop` 的执行结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SemOpOutcome {
    Done,
    Blocked { num: u16, for_zero: bool },
}

#[derive(Default)]
struct SysvInner {
    next_msg_id: i32,
    msg_queues: BTreeMap<i32, MsgQueue>,
    next_sem_id: i32,
    sem_sets: BTreeMap<i32, SemSet>,
}

/// 阻塞在 `msgsnd` 上的状态。
pub(super) struct PendingMsgSend {
    pub msqid: i32,
    pub mtype: i64,
    pub data: Vec<u8>,
}

/// 阻塞在 `msgrcv` 上的状态。
pub(super) struct PendingMsgRecv {
    pub msqid: i32,
    pub msgp: usize,
    pub msgsz: usize,
    pub msgtyp: i64,
    pub msgflg: usize,
}

/// 阻塞在 `semop`/`semtimedop` 上的状态。
pub(super) struct PendingSemOp {
    pub semid: i32,
    pub ops: Vec<SemBuf>,
    pub deadline: Option<u64>,
    pub blocked_num: u16,
    pub blocked_for_zero: bool,
}

/// 进程组间共享的 System V 消息队列与信号量表。
#[derive(Default)]
pub(super) struct SysvIpcTable {
    inner: RefCell<SysvInner>,
}

impl SysvIpcTable {
    pub fn msgget(&self, key: i32, msgflg: usize, creds: &Creds) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();
        if key != IPC_PRIVATE
            && let Some(q) = inner.msg_queues.values().find(|q| q.perm.key == key)
        {
            if msgflg & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
                return Err(EEXIST);
            }
            let req = ipc_req_mode(msgflg);
            if req != 0 {
                q.perm.check_perm(creds, req)?;
            }
            return Ok(q.id as usize);
        }
        if key != IPC_PRIVATE && msgflg & IPC_CREAT == 0 {
            return Err(ENOENT);
        }
        if inner.msg_queues.len() >= MSGMNI {
            return Err(ENOSPC);
        }
        inner.next_msg_id = inner.next_msg_id.checked_add(1).ok_or(ENOSPC)?;
        let id = inner.next_msg_id;
        let now = now_secs();
        inner.msg_queues.insert(
            id,
            MsgQueue {
                id,
                perm: IpcPerm {
                    key,
                    uid: creds.euid,
                    gid: creds.egid,
                    cuid: creds.euid,
                    cgid: creds.egid,
                    mode: (msgflg & 0o777) as u16,
                    seq: (id as u16) & 0x7fff,
                },
                stime: 0,
                rtime: 0,
                ctime: now,
                cbytes: 0,
                qbytes: MSGMNB,
                lspid: 0,
                lrpid: 0,
                messages: VecDeque::new(),
            },
        );
        Ok(id as usize)
    }

    pub fn try_msgsnd(
        &self,
        msqid: i32,
        mtype: i64,
        data: &[u8],
        creds: &Creds,
        pid: usize,
        from_wait: bool,
    ) -> Result<bool> {
        let mut inner = self.inner.borrow_mut();
        let q = inner
            .msg_queues
            .get_mut(&msqid)
            .ok_or(if from_wait { EIDRM } else { EINVAL })?;
        if !from_wait {
            q.perm.check_perm(creds, 0o2)?;
        }
        if q.cbytes.saturating_add(data.len()) > q.qbytes
            || q.messages.len().saturating_add(1) > q.qbytes
        {
            return Ok(false);
        }
        let mut owned = Vec::new();
        owned.try_reserve_exact(data.len()).map_err(|_| ENOMEM)?;
        owned.extend_from_slice(data);
        q.messages.try_reserve(1).map_err(|_| ENOMEM)?;
        q.cbytes += owned.len();
        q.messages.push_back(MsgEntry { mtype, data: owned });
        q.stime = now_secs();
        q.lspid = pid as i32;
        Ok(true)
    }

    pub fn msgsnd_prepare(
        &self,
        memory: &Memory,
        msqid: i32,
        msgp: usize,
        msgsz: usize,
    ) -> Result<(i64, Vec<u8>)> {
        if msqid < 0 || msgsz > MSGMAX {
            return Err(EINVAL);
        }
        let mut hdr = [0u8; 8];
        memory.read(msgp, &mut hdr)?;
        let mtype = i64::from_le_bytes(hdr);
        if mtype <= 0 {
            return Err(EINVAL);
        }
        let mut data = Vec::new();
        data.try_reserve_exact(msgsz).map_err(|_| ENOMEM)?;
        data.resize(msgsz, 0);
        if msgsz > 0 {
            memory.read(msgp.checked_add(8).ok_or(EFAULT)?, &mut data)?;
        }
        Ok((mtype, data))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn try_msgrcv(
        &self,
        memory: &Memory,
        msqid: i32,
        msgp: usize,
        msgsz: usize,
        msgtyp: i64,
        msgflg: usize,
        creds: &Creds,
        pid: usize,
        from_wait: bool,
    ) -> Result<Option<usize>> {
        if msqid < 0 || msgsz > isize::MAX as usize {
            return Err(EINVAL);
        }
        let msg_copy = msgflg & MSG_COPY != 0;
        if msg_copy && (msgflg & IPC_NOWAIT == 0 || msgflg & MSG_EXCEPT != 0) {
            return Err(EINVAL);
        }
        let mut inner = self.inner.borrow_mut();
        let q = inner
            .msg_queues
            .get_mut(&msqid)
            .ok_or(if from_wait { EIDRM } else { EINVAL })?;
        if !from_wait {
            q.perm.check_perm(creds, 0o4)?;
        }
        let idx = if msg_copy {
            let Ok(i) = usize::try_from(msgtyp) else {
                return Ok(None);
            };
            if i >= q.messages.len() {
                return Ok(None);
            }
            i
        } else {
            let Some(i) = q.find_msg_index(msgtyp, msgflg) else {
                return Ok(None);
            };
            i
        };
        let msg_len = q.messages[idx].data.len();
        if msg_len > msgsz && msgflg & MSG_NOERROR == 0 {
            return Err(E2BIG);
        }
        let copy_len = msg_len.min(msgsz);
        let total_len = 8usize.checked_add(copy_len).ok_or(EFAULT)?;
        // 先整段校验目标用户缓冲可写性，避免部分写入或误消耗队列消息。
        memory.check(msgp, total_len, true)?;
        let mtype = q.messages[idx].mtype;
        memory.write(msgp, &mtype.to_le_bytes())?;
        if copy_len > 0 {
            memory.write(
                msgp.checked_add(8).ok_or(EFAULT)?,
                &q.messages[idx].data[..copy_len],
            )?;
        }
        if !msg_copy {
            let removed = q.messages.remove(idx).unwrap();
            q.cbytes = q.cbytes.saturating_sub(removed.data.len());
            q.rtime = now_secs();
            q.lrpid = pid as i32;
        }
        Ok(Some(copy_len))
    }

    pub fn msgctl(
        &self,
        memory: &Memory,
        msqid: i32,
        cmd: usize,
        buf: usize,
        creds: &Creds,
    ) -> Result<usize> {
        if msqid < 0 {
            return Err(EINVAL);
        }
        let mut inner = self.inner.borrow_mut();
        let cmd = (cmd as u32) as usize;
        match cmd {
            IPC_RMID => {
                let q = inner.msg_queues.get(&msqid).ok_or(EINVAL)?;
                if !q.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                inner.msg_queues.remove(&msqid);
                Ok(0)
            }
            IPC_STAT => {
                let q = inner.msg_queues.get(&msqid).ok_or(EINVAL)?;
                q.perm.check_perm(creds, 0o4)?;
                memory.write(buf, &q.to_ds().to_bytes())?;
                Ok(0)
            }
            MSG_STAT | MSG_STAT_ANY => {
                let idx = usize::try_from(msqid).map_err(|_| EINVAL)?;
                let q = inner.msg_queues.values().nth(idx).ok_or(EINVAL)?;
                if cmd == MSG_STAT {
                    q.perm.check_perm(creds, 0o4)?;
                }
                memory.write(buf, &q.to_ds().to_bytes())?;
                Ok(q.id as usize)
            }
            IPC_SET => {
                let mut raw = [0u8; Msqid64Ds::SIZE];
                memory.read(buf, &mut raw)?;
                let ds = Msqid64Ds::from_bytes(&raw);
                let q = inner.msg_queues.get_mut(&msqid).ok_or(EINVAL)?;
                if !q.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                if ds.msg_perm.uid == u32::MAX || ds.msg_perm.gid == u32::MAX {
                    return Err(EINVAL);
                }
                let new_qbytes = ds.msg_qbytes as usize;
                if new_qbytes > MSGMNB && creds.euid != 0 {
                    return Err(EPERM);
                }
                q.perm.uid = ds.msg_perm.uid;
                q.perm.gid = ds.msg_perm.gid;
                q.perm.mode = (ds.msg_perm.mode as u16) & 0o777;
                q.qbytes = new_qbytes;
                q.ctime = now_secs();
                Ok(0)
            }
            IPC_INFO | MSG_INFO => {
                let (pool, map, tql) = if cmd == MSG_INFO {
                    let queues = inner.msg_queues.len() as i32;
                    let msgs: i32 = inner
                        .msg_queues
                        .values()
                        .map(|q| q.messages.len() as i32)
                        .sum();
                    let bytes: i32 = inner.msg_queues.values().map(|q| q.cbytes as i32).sum();
                    (queues, msgs, bytes)
                } else {
                    (
                        (MSGMNI * MSGMNB / 1024) as i32,
                        MSGMNB as i32,
                        MSGMNI as i32,
                    )
                };
                let info = MsgInfo {
                    msgpool: pool,
                    msgmap: map,
                    msgmax: MSGMAX as i32,
                    msgmnb: MSGMNB as i32,
                    msgmni: MSGMNI as i32,
                    msgssz: 16,
                    msgtql: tql,
                    msgseg: 0xffff,
                    _pad: 0,
                };
                memory.write(buf, &info.to_bytes())?;
                Ok(inner.msg_queues.len().saturating_sub(1))
            }
            _ => Err(EINVAL),
        }
    }

    pub fn semget(&self, key: i32, nsems: i32, semflg: usize, creds: &Creds) -> Result<usize> {
        if nsems < 0 || nsems as usize > SEMMSL {
            return Err(EINVAL);
        }
        let mut inner = self.inner.borrow_mut();
        if key != IPC_PRIVATE
            && let Some(set) = inner.sem_sets.values().find(|s| s.perm.key == key)
        {
            if semflg & (IPC_CREAT | IPC_EXCL) == (IPC_CREAT | IPC_EXCL) {
                return Err(EEXIST);
            }
            let req = ipc_req_mode(semflg);
            if req != 0 {
                set.perm.check_perm(creds, req)?;
            }
            if nsems as usize > set.sems.len() {
                return Err(EINVAL);
            }
            return Ok(set.id as usize);
        }
        if key != IPC_PRIVATE && semflg & IPC_CREAT == 0 {
            return Err(ENOENT);
        }
        if nsems == 0 {
            return Err(EINVAL);
        }
        if inner.sem_sets.len() >= SEMMNI {
            return Err(ENOSPC);
        }
        let total_sems: usize = inner.sem_sets.values().map(|s| s.sems.len()).sum();
        if total_sems + nsems as usize > SEMMNS {
            return Err(ENOSPC);
        }
        inner.next_sem_id = inner.next_sem_id.checked_add(1).ok_or(ENOSPC)?;
        let id = inner.next_sem_id;
        let now = now_secs();
        inner.sem_sets.insert(
            id,
            SemSet {
                id,
                perm: IpcPerm {
                    key,
                    uid: creds.euid,
                    gid: creds.egid,
                    cuid: creds.euid,
                    cgid: creds.egid,
                    mode: (semflg & 0o777) as u16,
                    seq: (id as u16) & 0x7fff,
                },
                otime: 0,
                ctime: now,
                sems: vec![SemEntry::default(); nsems as usize],
                undo: BTreeMap::new(),
            },
        );
        Ok(id as usize)
    }

    pub fn read_semops(&self, memory: &Memory, sops: usize, nsops: usize) -> Result<Vec<SemBuf>> {
        if nsops == 0 {
            return Err(EINVAL);
        }
        if nsops > SEMOPM {
            return Err(E2BIG);
        }
        let byte_len = nsops.checked_mul(SemBuf::SIZE).ok_or(EINVAL)?;
        let mut raw = Vec::new();
        raw.try_reserve_exact(byte_len).map_err(|_| ENOMEM)?;
        raw.resize(byte_len, 0);
        memory.read(sops, &mut raw)?;
        let mut ops = Vec::with_capacity(nsops);
        for chunk in raw.as_chunks::<{ SemBuf::SIZE }>().0 {
            ops.push(SemBuf::from_bytes(chunk));
        }
        Ok(ops)
    }

    /// 原子尝试执行 `semop`；返回 `Done` 表示已完成，`Blocked` 表示需要阻塞（且未设 `IPC_NOWAIT`）。
    pub fn try_semop(
        &self,
        semid: i32,
        ops: &[SemBuf],
        creds: &Creds,
        tgid: usize,
        undo_id: usize,
        from_wait: bool,
    ) -> Result<SemOpOutcome> {
        let mut inner = self.inner.borrow_mut();
        let set = inner
            .sem_sets
            .get_mut(&semid)
            .ok_or(if from_wait { EIDRM } else { EINVAL })?;
        let mut need_write = false;
        for op in ops {
            if usize::from(op.sem_num) >= set.sems.len() {
                return Err(EFBIG);
            }
            if op.sem_op != 0 {
                need_write = true;
            }
        }
        // Linux `do_semtimedop` 按整批操作是否存在非零改动二选一：有改动检写权限(0o2)，否则检读权限(0o4)。
        let req = if need_write { 0o2 } else { 0o4 };
        if !from_wait {
            set.perm.check_perm(creds, req)?;
        }

        // 先在临时副本上逐项验证全部操作与 SEM_UNDO 越界，保证原子性。
        let mut vals: Vec<i32> = set.sems.iter().map(|s| s.val).collect();
        let mut undo_vals: Vec<i32> = set
            .undo
            .get(&undo_id)
            .cloned()
            .unwrap_or_else(|| vec![0; set.sems.len()]);
        let mut undo_touched = false;
        for op in ops {
            let idx = usize::from(op.sem_num);
            let cur = vals[idx];
            if op.sem_op > 0 {
                let next = cur + i32::from(op.sem_op);
                if next > SEMVMX {
                    return Err(ERANGE);
                }
                if op.sem_flg & SEM_UNDO != 0 {
                    let next_adj = undo_vals[idx] - i32::from(op.sem_op);
                    if !(-SEMVMX..=SEMVMX).contains(&next_adj) {
                        return Err(ERANGE);
                    }
                    undo_vals[idx] = next_adj;
                    undo_touched = true;
                }
                vals[idx] = next;
            } else if op.sem_op == 0 {
                if cur != 0 {
                    if op.sem_flg as usize & IPC_NOWAIT != 0 {
                        return Err(EAGAIN);
                    }
                    return Ok(SemOpOutcome::Blocked {
                        num: op.sem_num,
                        for_zero: true,
                    });
                }
            } else {
                let dec = -i32::from(op.sem_op);
                if cur < dec {
                    if op.sem_flg as usize & IPC_NOWAIT != 0 {
                        return Err(EAGAIN);
                    }
                    return Ok(SemOpOutcome::Blocked {
                        num: op.sem_num,
                        for_zero: false,
                    });
                }
                if op.sem_flg & SEM_UNDO != 0 {
                    let next_adj = undo_vals[idx] + dec;
                    if !(-SEMVMX..=SEMVMX).contains(&next_adj) {
                        return Err(ERANGE);
                    }
                    undo_vals[idx] = next_adj;
                    undo_touched = true;
                }
                vals[idx] = cur - dec;
            }
        }
        // 提交更新。
        for (idx, val) in vals.into_iter().enumerate() {
            if set.sems[idx].val != val || ops.iter().any(|o| usize::from(o.sem_num) == idx) {
                set.sems[idx].val = val;
                set.sems[idx].pid = tgid as i32;
            }
        }
        if undo_touched {
            set.undo.insert(undo_id, undo_vals);
        }
        set.otime = now_secs();
        Ok(SemOpOutcome::Done)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn semctl(
        &self,
        memory: &Memory,
        semid: i32,
        semnum: i32,
        cmd: usize,
        arg: usize,
        creds: &Creds,
        tgid: usize,
        ncnt: usize,
        zcnt: usize,
    ) -> Result<usize> {
        if semid < 0 {
            return Err(EINVAL);
        }
        let mut inner = self.inner.borrow_mut();
        let cmd = (cmd as u32) as usize;
        match cmd {
            IPC_RMID => {
                let set = inner.sem_sets.get(&semid).ok_or(EINVAL)?;
                if !set.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                inner.sem_sets.remove(&semid);
                Ok(0)
            }
            IPC_STAT => {
                let set = inner.sem_sets.get(&semid).ok_or(EINVAL)?;
                set.perm.check_perm(creds, 0o4)?;
                memory.write(arg, &set.to_ds().to_bytes())?;
                Ok(0)
            }
            SEM_STAT | SEM_STAT_ANY => {
                let idx = usize::try_from(semid).map_err(|_| EINVAL)?;
                let set = inner.sem_sets.values().nth(idx).ok_or(EINVAL)?;
                if cmd == SEM_STAT {
                    set.perm.check_perm(creds, 0o4)?;
                }
                memory.write(arg, &set.to_ds().to_bytes())?;
                Ok(set.id as usize)
            }
            IPC_SET => {
                let mut raw = [0u8; Semid64Ds::SIZE];
                memory.read(arg, &mut raw)?;
                let ds = Semid64Ds::from_bytes(&raw);
                let set = inner.sem_sets.get_mut(&semid).ok_or(EINVAL)?;
                if !set.perm.is_owner(creds.euid) {
                    return Err(EPERM);
                }
                if ds.sem_perm.uid == u32::MAX || ds.sem_perm.gid == u32::MAX {
                    return Err(EINVAL);
                }
                set.perm.uid = ds.sem_perm.uid;
                set.perm.gid = ds.sem_perm.gid;
                set.perm.mode = (ds.sem_perm.mode as u16) & 0o777;
                set.ctime = now_secs();
                Ok(0)
            }
            IPC_INFO | SEM_INFO => {
                let (usz, aem) = if cmd == SEM_INFO {
                    let sets = inner.sem_sets.len() as i32;
                    let total: i32 = inner.sem_sets.values().map(|s| s.sems.len() as i32).sum();
                    (sets, total)
                } else {
                    (20, SEMVMX)
                };
                let info = SemInfo {
                    semmap: SEMMNI as i32,
                    semmni: SEMMNI as i32,
                    semmns: SEMMNS as i32,
                    semmnu: SEMMNS as i32,
                    semmsl: SEMMSL as i32,
                    semopm: SEMOPM as i32,
                    semume: SEMOPM as i32,
                    semusz: usz,
                    semvmx: SEMVMX,
                    semaem: aem,
                };
                memory.write(arg, &info.to_bytes())?;
                Ok(inner.sem_sets.len().saturating_sub(1))
            }
            SEM_GETVAL | SEM_GETPID | SEM_GETNCNT | SEM_GETZCNT => {
                let set = inner.sem_sets.get(&semid).ok_or(EINVAL)?;
                set.perm.check_perm(creds, 0o4)?;
                let idx = usize::try_from(semnum).map_err(|_| EINVAL)?;
                let sem = set.sems.get(idx).ok_or(EINVAL)?;
                Ok(match cmd {
                    SEM_GETVAL => sem.val as usize,
                    SEM_GETPID => sem.pid as usize,
                    SEM_GETNCNT => ncnt,
                    _ => zcnt,
                })
            }
            SEM_SETVAL => {
                let val = arg as i32;
                if !(0..=SEMVMX).contains(&val) {
                    return Err(ERANGE);
                }
                let set = inner.sem_sets.get_mut(&semid).ok_or(EINVAL)?;
                set.perm.check_perm(creds, 0o2)?;
                let idx = usize::try_from(semnum).map_err(|_| EINVAL)?;
                let sem = set.sems.get_mut(idx).ok_or(EINVAL)?;
                sem.val = val;
                sem.pid = tgid as i32;
                for u in set.undo.values_mut() {
                    u[idx] = 0;
                }
                set.ctime = now_secs();
                Ok(0)
            }
            SEM_GETALL => {
                let set = inner.sem_sets.get(&semid).ok_or(EINVAL)?;
                set.perm.check_perm(creds, 0o4)?;
                let mut out = Vec::with_capacity(set.sems.len() * 2);
                for s in &set.sems {
                    out.extend_from_slice(&(s.val as u16).to_le_bytes());
                }
                memory.write(arg, &out)?;
                Ok(0)
            }
            SEM_SETALL => {
                let set = inner.sem_sets.get_mut(&semid).ok_or(EINVAL)?;
                set.perm.check_perm(creds, 0o2)?;
                let mut raw = vec![0u8; set.sems.len() * 2];
                memory.read(arg, &mut raw)?;
                let mut vals = Vec::with_capacity(set.sems.len());
                for chunk in raw.as_chunks::<2>().0 {
                    let v = u16::from_le_bytes([chunk[0], chunk[1]]) as i32;
                    if v > SEMVMX {
                        return Err(ERANGE);
                    }
                    vals.push(v);
                }
                for (sem, val) in set.sems.iter_mut().zip(vals) {
                    sem.val = val;
                    sem.pid = tgid as i32;
                }
                set.undo.clear();
                set.ctime = now_secs();
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }

    /// 共享同一 `SEM_UNDO` 撤销表的最后一个任务退出时应用其登记的所有调整值。
    pub fn on_undo_exit(&self, undo_id: usize, tgid: usize) {
        let mut inner = self.inner.borrow_mut();
        let mut updated = false;
        let mut now = 0i64;
        for set in inner.sem_sets.values_mut() {
            if let Some(adjusts) = set.undo.remove(&undo_id) {
                let mut set_changed = false;
                for (sem, adj) in set.sems.iter_mut().zip(adjusts) {
                    if adj != 0 {
                        sem.val = (sem.val + adj).clamp(0, SEMVMX);
                        sem.pid = tgid as i32;
                        set_changed = true;
                    }
                }
                if set_changed {
                    if !updated {
                        now = now_secs();
                        updated = true;
                    }
                    set.otime = now;
                }
            }
        }
    }
}
