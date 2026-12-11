//! 架构无关的 `/dev/loop-control` 与 `/dev/loop*` 回环块设备实现（无 `unsafe`）。

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::block::{BLOCK_SIZE, BlockError, SharedBlockDevice};
use crate::fs::error::FsError;
use crate::fs::vfs::OpenFileDescription;

/// 默认预创建的回环设备数量（`/dev/loop0`..`/dev/loop7`）。
pub const DEFAULT_LOOP_DEVS: u32 = 8;
/// 允许动态扩展的最大回环设备编号上限。
pub const MAX_LOOP_DEVS: u32 = 16;

pub const LO_NAME_SIZE: usize = 64;
pub const LO_KEY_SIZE: usize = 32;

pub const LO_FLAGS_READ_ONLY: u32 = 1;
pub const LO_FLAGS_AUTOCLEAR: u32 = 4;
pub const LO_FLAGS_PARTSCAN: u32 = 8;
pub const LO_FLAGS_DIRECT_IO: u32 = 16;

pub const LOOP_CONFIGURE_SETTABLE_FLAGS: u32 = LO_FLAGS_READ_ONLY | LO_FLAGS_AUTOCLEAR;
pub const LOOP_SET_STATUS_ALLOWED_FLAGS: u32 = LO_FLAGS_READ_ONLY | LO_FLAGS_AUTOCLEAR;

/// RV64 Linux `struct loop_info64`（`include/uapi/linux/loop.h`，232 字节）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LoopInfo64 {
    pub lo_device: u64,
    pub lo_inode: u64,
    pub lo_rdevice: u64,
    pub lo_offset: u64,
    pub lo_sizelimit: u64,
    pub lo_number: u32,
    pub lo_encrypt_type: u32,
    pub lo_encrypt_key_size: u32,
    pub lo_flags: u32,
    pub lo_file_name: [u8; LO_NAME_SIZE],
    pub lo_crypt_name: [u8; LO_NAME_SIZE],
    pub lo_encrypt_key: [u8; LO_KEY_SIZE],
    pub lo_init: [u64; 2],
}
const _: () = assert!(core::mem::size_of::<LoopInfo64>() == 232);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_device) == 0);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_inode) == 8);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_rdevice) == 16);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_offset) == 24);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_sizelimit) == 32);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_number) == 40);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_encrypt_type) == 44);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_encrypt_key_size) == 48);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_flags) == 52);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_file_name) == 56);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_crypt_name) == 120);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_encrypt_key) == 184);
const _: () = assert!(core::mem::offset_of!(LoopInfo64, lo_init) == 216);

impl Default for LoopInfo64 {
    fn default() -> Self {
        Self {
            lo_device: 0,
            lo_inode: 0,
            lo_rdevice: 0,
            lo_offset: 0,
            lo_sizelimit: 0,
            lo_number: 0,
            lo_encrypt_type: 0,
            lo_encrypt_key_size: 0,
            lo_flags: 0,
            lo_file_name: [0; LO_NAME_SIZE],
            lo_crypt_name: [0; LO_NAME_SIZE],
            lo_encrypt_key: [0; LO_KEY_SIZE],
            lo_init: [0; 2],
        }
    }
}

impl LoopInfo64 {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.lo_device.to_le_bytes());
        out[8..16].copy_from_slice(&self.lo_inode.to_le_bytes());
        out[16..24].copy_from_slice(&self.lo_rdevice.to_le_bytes());
        out[24..32].copy_from_slice(&self.lo_offset.to_le_bytes());
        out[32..40].copy_from_slice(&self.lo_sizelimit.to_le_bytes());
        out[40..44].copy_from_slice(&self.lo_number.to_le_bytes());
        out[44..48].copy_from_slice(&self.lo_encrypt_type.to_le_bytes());
        out[48..52].copy_from_slice(&self.lo_encrypt_key_size.to_le_bytes());
        out[52..56].copy_from_slice(&self.lo_flags.to_le_bytes());
        out[56..120].copy_from_slice(&self.lo_file_name);
        out[120..184].copy_from_slice(&self.lo_crypt_name);
        out[184..216].copy_from_slice(&self.lo_encrypt_key);
        out[216..224].copy_from_slice(&self.lo_init[0].to_le_bytes());
        out[224..232].copy_from_slice(&self.lo_init[1].to_le_bytes());
        out
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        let mut lo_file_name = [0u8; LO_NAME_SIZE];
        lo_file_name.copy_from_slice(&raw[56..120]);
        let mut lo_crypt_name = [0u8; LO_NAME_SIZE];
        lo_crypt_name.copy_from_slice(&raw[120..184]);
        let mut lo_encrypt_key = [0u8; LO_KEY_SIZE];
        lo_encrypt_key.copy_from_slice(&raw[184..216]);
        Self {
            lo_device: u64::from_le_bytes(raw[0..8].try_into().unwrap()),
            lo_inode: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
            lo_rdevice: u64::from_le_bytes(raw[16..24].try_into().unwrap()),
            lo_offset: u64::from_le_bytes(raw[24..32].try_into().unwrap()),
            lo_sizelimit: u64::from_le_bytes(raw[32..40].try_into().unwrap()),
            lo_number: u32::from_le_bytes(raw[40..44].try_into().unwrap()),
            lo_encrypt_type: u32::from_le_bytes(raw[44..48].try_into().unwrap()),
            lo_encrypt_key_size: u32::from_le_bytes(raw[48..52].try_into().unwrap()),
            lo_flags: u32::from_le_bytes(raw[52..56].try_into().unwrap()),
            lo_file_name,
            lo_crypt_name,
            lo_encrypt_key,
            lo_init: [
                u64::from_le_bytes(raw[216..224].try_into().unwrap()),
                u64::from_le_bytes(raw[224..232].try_into().unwrap()),
            ],
        }
    }
}

/// RV64 Linux `struct loop_config`（`include/uapi/linux/loop.h`，304 字节）。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LoopConfig {
    pub fd: u32,
    pub block_size: u32,
    pub info: LoopInfo64,
    pub reserved: [u64; 8],
}
const _: () = assert!(core::mem::size_of::<LoopConfig>() == 304);
const _: () = assert!(core::mem::offset_of!(LoopConfig, fd) == 0);
const _: () = assert!(core::mem::offset_of!(LoopConfig, block_size) == 4);
const _: () = assert!(core::mem::offset_of!(LoopConfig, info) == 8);
const _: () = assert!(core::mem::offset_of!(LoopConfig, reserved) == 240);

impl LoopConfig {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn validate_params(&self) -> Result<(), FsError> {
        if self.reserved.iter().any(|&v| v != 0) {
            return Err(FsError::InvalidInput);
        }
        if self.block_size != 0
            && (!(512..=4096).contains(&self.block_size) || !self.block_size.is_power_of_two())
        {
            return Err(FsError::InvalidInput);
        }
        if self.info.lo_encrypt_type != 0 || self.info.lo_encrypt_key_size != 0 {
            return Err(FsError::InvalidInput);
        }
        if self.info.lo_flags & !LOOP_CONFIGURE_SETTABLE_FLAGS != 0 {
            return Err(FsError::InvalidInput);
        }
        if self.info.lo_offset > i64::MAX as u64 || self.info.lo_sizelimit > i64::MAX as u64 {
            return Err(FsError::Overflow);
        }
        Ok(())
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        let info_raw: &[u8; LoopInfo64::SIZE] = raw[8..240].try_into().unwrap();
        let mut reserved = [0u64; 8];
        for (i, slot) in reserved.iter_mut().enumerate() {
            let start = 240 + i * 8;
            *slot = u64::from_le_bytes(raw[start..start + 8].try_into().unwrap());
        }
        Self {
            fd: u32::from_le_bytes(raw[0..4].try_into().unwrap()),
            block_size: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            info: LoopInfo64::from_bytes(info_raw),
            reserved,
        }
    }
}

/// RV64 Linux `struct loop_info`（`include/uapi/linux/loop.h`，`__kernel_old_dev_t = u32`，160 字节）。
#[repr(C)]
#[derive(Clone, Copy)]
pub struct LoopInfo {
    pub lo_number: i32,
    pub lo_device: u32,
    pub lo_inode: u64,
    pub lo_rdevice: u32,
    pub lo_offset: i32,
    pub lo_encrypt_type: i32,
    pub lo_encrypt_key_size: i32,
    pub lo_flags: i32,
    pub lo_name: [u8; LO_NAME_SIZE],
    pub lo_encrypt_key: [u8; LO_KEY_SIZE],
    pub _pad: u32,
    pub lo_init: [u64; 2],
    pub reserved: [u8; 4],
    pub _tail_pad: [u8; 4],
}
const _: () = assert!(core::mem::size_of::<LoopInfo>() == 160);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_number) == 0);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_device) == 4);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_inode) == 8);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_rdevice) == 16);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_offset) == 20);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_encrypt_type) == 24);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_encrypt_key_size) == 28);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_flags) == 32);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_name) == 36);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_encrypt_key) == 100);
const _: () = assert!(core::mem::offset_of!(LoopInfo, lo_init) == 136);
const _: () = assert!(core::mem::offset_of!(LoopInfo, reserved) == 152);

impl Default for LoopInfo {
    fn default() -> Self {
        Self {
            lo_number: 0,
            lo_device: 0,
            lo_inode: 0,
            lo_rdevice: 0,
            lo_offset: 0,
            lo_encrypt_type: 0,
            lo_encrypt_key_size: 0,
            lo_flags: 0,
            lo_name: [0; LO_NAME_SIZE],
            lo_encrypt_key: [0; LO_KEY_SIZE],
            _pad: 0,
            lo_init: [0; 2],
            reserved: [0; 4],
            _tail_pad: [0; 4],
        }
    }
}

impl LoopInfo {
    pub const SIZE: usize = core::mem::size_of::<Self>();

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.lo_number.to_le_bytes());
        out[4..8].copy_from_slice(&self.lo_device.to_le_bytes());
        out[8..16].copy_from_slice(&self.lo_inode.to_le_bytes());
        out[16..20].copy_from_slice(&self.lo_rdevice.to_le_bytes());
        out[20..24].copy_from_slice(&self.lo_offset.to_le_bytes());
        out[24..28].copy_from_slice(&self.lo_encrypt_type.to_le_bytes());
        out[28..32].copy_from_slice(&self.lo_encrypt_key_size.to_le_bytes());
        out[32..36].copy_from_slice(&self.lo_flags.to_le_bytes());
        out[36..100].copy_from_slice(&self.lo_name);
        out[100..132].copy_from_slice(&self.lo_encrypt_key);
        out[132..136].copy_from_slice(&self._pad.to_le_bytes());
        out[136..144].copy_from_slice(&self.lo_init[0].to_le_bytes());
        out[144..152].copy_from_slice(&self.lo_init[1].to_le_bytes());
        out[152..156].copy_from_slice(&self.reserved);
        out[156..160].copy_from_slice(&self._tail_pad);
        out
    }

    pub fn from_bytes(raw: &[u8; Self::SIZE]) -> Self {
        let mut lo_name = [0u8; LO_NAME_SIZE];
        lo_name.copy_from_slice(&raw[36..100]);
        let mut lo_encrypt_key = [0u8; LO_KEY_SIZE];
        lo_encrypt_key.copy_from_slice(&raw[100..132]);
        let mut reserved = [0u8; 4];
        reserved.copy_from_slice(&raw[152..156]);
        let mut _tail_pad = [0u8; 4];
        _tail_pad.copy_from_slice(&raw[156..160]);
        Self {
            lo_number: i32::from_le_bytes(raw[0..4].try_into().unwrap()),
            lo_device: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            lo_inode: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
            lo_rdevice: u32::from_le_bytes(raw[16..20].try_into().unwrap()),
            lo_offset: i32::from_le_bytes(raw[20..24].try_into().unwrap()),
            lo_encrypt_type: i32::from_le_bytes(raw[24..28].try_into().unwrap()),
            lo_encrypt_key_size: i32::from_le_bytes(raw[28..32].try_into().unwrap()),
            lo_flags: i32::from_le_bytes(raw[32..36].try_into().unwrap()),
            lo_name,
            lo_encrypt_key,
            _pad: u32::from_le_bytes(raw[132..136].try_into().unwrap()),
            lo_init: [
                u64::from_le_bytes(raw[136..144].try_into().unwrap()),
                u64::from_le_bytes(raw[144..152].try_into().unwrap()),
            ],
            reserved,
            _tail_pad,
        }
    }
}

struct LoopInner {
    backing: Option<Arc<OpenFileDescription>>,
    offset: u64,
    sizelimit: u64,
    sectors: u64,
    flags: u32,
    block_size: u32,
    file_name: [u8; LO_NAME_SIZE],
    backing_ro: bool,
    bind_gen: u64,
}

/// 单个回环块设备（`/dev/loop<n>`），绑定任意普通文件后作为 `SharedBlockDevice` 读写与挂载。
pub struct LoopDevice {
    number: u32,
    inner: Mutex<LoopInner>,
}

impl LoopDevice {
    pub fn new(number: u32) -> Self {
        Self {
            number,
            inner: Mutex::new(LoopInner {
                backing: None,
                offset: 0,
                sizelimit: 0,
                sectors: 0,
                flags: 0,
                block_size: BLOCK_SIZE as u32,
                file_name: [0u8; LO_NAME_SIZE],
                backing_ro: false,
                bind_gen: 0,
            }),
        }
    }

    pub fn number(&self) -> u32 {
        self.number
    }

    pub fn dev_key(self: &Arc<Self>) -> usize {
        Arc::as_ptr(self) as *const () as usize
    }

    pub fn is_bound(&self) -> bool {
        self.inner.lock().backing.is_some()
    }

    pub fn bind_gen(&self) -> u64 {
        self.inner.lock().bind_gen
    }

    pub fn autoclear_enabled(&self) -> bool {
        let st = self.inner.lock();
        st.backing.is_some() && st.flags & LO_FLAGS_AUTOCLEAR != 0
    }

    pub fn set_autoclear(&self, enable: bool) {
        let mut st = self.inner.lock();
        if st.backing.is_some() {
            if enable {
                st.flags |= LO_FLAGS_AUTOCLEAR;
            } else {
                st.flags &= !LO_FLAGS_AUTOCLEAR;
            }
        }
    }

    pub fn set_read_only(&self, ro: bool) -> Result<(), FsError> {
        let mut st = self.inner.lock();
        if !ro && st.backing_ro {
            return Err(FsError::PermissionDenied);
        }
        if ro {
            st.flags |= LO_FLAGS_READ_ONLY;
        } else {
            st.flags &= !LO_FLAGS_READ_ONLY;
        }
        Ok(())
    }

    pub fn block_size(&self) -> u32 {
        self.inner.lock().block_size
    }

    pub fn set_fd(
        &self,
        backing: Arc<OpenFileDescription>,
        backing_ro: bool,
        read_only: bool,
        name: &str,
    ) -> Result<(), FsError> {
        let file_size = backing.stat()?.size;
        let mut st = self.inner.lock();
        if st.backing.is_some() {
            return Err(FsError::Busy);
        }
        let effective_ro = backing_ro || read_only;
        st.backing = Some(backing);
        st.offset = 0;
        st.sizelimit = 0;
        st.block_size = BLOCK_SIZE as u32;
        st.sectors = Self::calc_sectors(file_size, 0, 0, st.block_size);
        st.flags = if effective_ro { LO_FLAGS_READ_ONLY } else { 0 };
        st.file_name = encode_name64(name);
        st.backing_ro = backing_ro;
        st.bind_gen = st.bind_gen.wrapping_add(1);
        Ok(())
    }

    /// 原子取出底层 `backing` 供调用方在释放 `op_lock` 与 `inner` 锁后再 `drop`，避免锁重入死锁。
    pub fn take_backing(&self) -> Result<Option<Arc<OpenFileDescription>>, FsError> {
        let mut st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        let old = st.backing.take();
        st.offset = 0;
        st.sizelimit = 0;
        st.sectors = 0;
        st.flags = 0;
        st.block_size = BLOCK_SIZE as u32;
        st.file_name = [0u8; LO_NAME_SIZE];
        st.backing_ro = false;
        st.bind_gen = st.bind_gen.wrapping_add(1);
        Ok(old)
    }

    /// 若当前仍处于 `expected_gen` 绑定且开启 `LO_FLAGS_AUTOCLEAR`，原子取出底层 `backing`
    /// 供调用方在释放 VFS 锁后 `drop`，避免竞态与锁重入死锁。
    pub fn take_backing_if_autoclear(&self, expected_gen: u64) -> Option<Arc<OpenFileDescription>> {
        let mut st = self.inner.lock();
        if st.backing.is_none() || st.flags & LO_FLAGS_AUTOCLEAR == 0 || st.bind_gen != expected_gen
        {
            return None;
        }
        let old = st.backing.take();
        st.offset = 0;
        st.sizelimit = 0;
        st.sectors = 0;
        st.flags = 0;
        st.block_size = BLOCK_SIZE as u32;
        st.file_name = [0u8; LO_NAME_SIZE];
        st.backing_ro = false;
        st.bind_gen = st.bind_gen.wrapping_add(1);
        old
    }

    pub fn clear_fd(&self) -> Result<(), FsError> {
        // 先在锁内取出 backing，释放 inner 锁后再 drop，避免 backing 关闭重入 VFS 锁。
        let old = self.take_backing()?;
        drop(old);
        Ok(())
    }

    /// `LOOP_CHANGE_FD`：在只读绑定状态下替换为同大小的普通文件，并在锁外释放旧 `backing`。
    pub fn change_fd(
        &self,
        new_backing: Arc<OpenFileDescription>,
        new_backing_ro: bool,
        new_name: &str,
    ) -> Result<(), FsError> {
        let new_size = new_backing.stat()?.size;
        let old_backing = {
            let st = self.inner.lock();
            let Some(ref b) = st.backing else {
                return Err(FsError::NoDevice);
            };
            if st.flags & LO_FLAGS_READ_ONLY == 0 {
                return Err(FsError::InvalidInput);
            }
            b.clone()
        };
        let old_size = old_backing.stat()?.size;
        if new_size != old_size {
            return Err(FsError::InvalidInput);
        }
        let replaced = {
            let mut st = self.inner.lock();
            let Some(ref cur) = st.backing else {
                return Err(FsError::NoDevice);
            };
            if !Arc::ptr_eq(cur, &old_backing) {
                return Err(FsError::Busy);
            }
            if st.flags & LO_FLAGS_READ_ONLY == 0 {
                return Err(FsError::InvalidInput);
            }
            let prev = st.backing.replace(new_backing);
            st.backing_ro = new_backing_ro;
            st.sectors = Self::calc_sectors(new_size, st.offset, st.sizelimit, st.block_size);
            st.file_name = encode_name64(new_name);
            prev
        };
        drop(old_backing);
        drop(replaced);
        Ok(())
    }

    /// `LOOP_SET_CAPACITY`：按底层文件当前大小重新计算并刷新缓存的有效扇区数。
    pub fn set_capacity(&self) -> Result<(), FsError> {
        let backing = {
            let st = self.inner.lock();
            let Some(ref b) = st.backing else {
                return Err(FsError::NoDevice);
            };
            b.clone()
        };
        let file_size = backing.stat()?.size;
        let mut st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        st.sectors = Self::calc_sectors(file_size, st.offset, st.sizelimit, st.block_size);
        Ok(())
    }

    pub fn set_block_size(&self, block_size: u32) -> Result<(), FsError> {
        let backing = {
            let st = self.inner.lock();
            let Some(ref b) = st.backing else {
                return Err(FsError::NoDevice);
            };
            if !(512..=4096).contains(&block_size) || !block_size.is_power_of_two() {
                return Err(FsError::InvalidInput);
            }
            b.clone()
        };
        let file_size = backing.stat()?.size;
        let mut st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        st.block_size = block_size;
        st.sectors = Self::calc_sectors(file_size, st.offset, st.sizelimit, st.block_size);
        Ok(())
    }

    pub fn set_direct_io(&self, enable: bool) -> Result<(), FsError> {
        let st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        // 当前后端文件系统未提供 Direct I/O 路径，对齐 Linux 在不支持 O_DIRECT 的后端上返回 EINVAL。
        if enable {
            return Err(FsError::InvalidInput);
        }
        Ok(())
    }

    pub fn get_status64(&self) -> Result<LoopInfo64, FsError> {
        let (backing, offset, sizelimit, flags, file_name) = {
            let st = self.inner.lock();
            let Some(ref b) = st.backing else {
                return Err(FsError::NoDevice);
            };
            (b.clone(), st.offset, st.sizelimit, st.flags, st.file_name)
        };
        let meta = backing.stat()?;
        Ok(LoopInfo64 {
            lo_device: meta.dev,
            lo_inode: meta.ino,
            lo_rdevice: 0,
            lo_offset: offset,
            lo_sizelimit: sizelimit,
            lo_number: self.number,
            lo_encrypt_type: 0,
            lo_encrypt_key_size: 0,
            lo_flags: flags,
            lo_file_name: file_name,
            ..LoopInfo64::default()
        })
    }

    pub fn set_status64(&self, info: &LoopInfo64, mounted: bool) -> Result<(), FsError> {
        let backing = {
            let st = self.inner.lock();
            let Some(ref b) = st.backing else {
                return Err(FsError::NoDevice);
            };
            if info.lo_encrypt_type != 0
                || info.lo_encrypt_key_size != 0
                || info.lo_flags & !LOOP_SET_STATUS_ALLOWED_FLAGS != 0
            {
                return Err(FsError::InvalidInput);
            }
            if info.lo_offset > i64::MAX as u64 || info.lo_sizelimit > i64::MAX as u64 {
                return Err(FsError::Overflow);
            }
            if mounted && (info.lo_offset != st.offset || info.lo_sizelimit != st.sizelimit) {
                return Err(FsError::Busy);
            }
            b.clone()
        };
        let file_size = backing.stat()?.size;
        let mut st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        if mounted && (info.lo_offset != st.offset || info.lo_sizelimit != st.sizelimit) {
            return Err(FsError::Busy);
        }
        st.offset = info.lo_offset;
        st.sizelimit = info.lo_sizelimit;
        st.sectors = Self::calc_sectors(file_size, st.offset, st.sizelimit, st.block_size);
        // 对齐 Linux `LOOP_SET_STATUS_SETTABLE_FLAGS`：仅允许置/清 AUTOCLEAR，只读位由 BLKROSET 控制。
        st.flags = (st.flags & !LO_FLAGS_AUTOCLEAR) | (info.lo_flags & LO_FLAGS_AUTOCLEAR);
        if info.lo_file_name[0] != 0 {
            st.file_name = info.lo_file_name;
            st.file_name[LO_NAME_SIZE - 1] = 0;
        }
        Ok(())
    }

    pub fn get_status32(&self) -> Result<LoopInfo, FsError> {
        let info64 = self.get_status64()?;
        let lo_number = i32::try_from(info64.lo_number).map_err(|_| FsError::Overflow)?;
        let lo_device = u32::try_from(info64.lo_device).map_err(|_| FsError::Overflow)?;
        let lo_rdevice = u32::try_from(info64.lo_rdevice).map_err(|_| FsError::Overflow)?;
        let lo_offset = i32::try_from(info64.lo_offset).map_err(|_| FsError::Overflow)?;
        let lo_flags = i32::try_from(info64.lo_flags).map_err(|_| FsError::Overflow)?;
        Ok(LoopInfo {
            lo_number,
            lo_device,
            lo_inode: info64.lo_inode,
            lo_rdevice,
            lo_offset,
            lo_encrypt_type: 0,
            lo_encrypt_key_size: 0,
            lo_flags,
            lo_name: info64.lo_file_name,
            ..LoopInfo::default()
        })
    }

    pub fn set_status32(&self, info: &LoopInfo, mounted: bool) -> Result<(), FsError> {
        let flags = info.lo_flags as u32;
        let backing = {
            let st = self.inner.lock();
            let Some(ref b) = st.backing else {
                return Err(FsError::NoDevice);
            };
            if info.lo_encrypt_type != 0
                || info.lo_encrypt_key_size != 0
                || info.lo_offset < 0
                || flags & !LOOP_SET_STATUS_ALLOWED_FLAGS != 0
            {
                return Err(FsError::InvalidInput);
            }
            let new_offset = info.lo_offset as u64;
            // 对齐 Linux `loop_info64_from_old`：旧版 32 位接口不含 sizelimit，调用时将其归零。
            if mounted && (new_offset != st.offset || st.sizelimit != 0) {
                return Err(FsError::Busy);
            }
            b.clone()
        };
        let file_size = backing.stat()?.size;
        let new_offset = info.lo_offset as u64;
        let mut st = self.inner.lock();
        if st.backing.is_none() {
            return Err(FsError::NoDevice);
        }
        if mounted && (new_offset != st.offset || st.sizelimit != 0) {
            return Err(FsError::Busy);
        }
        st.offset = new_offset;
        st.sizelimit = 0;
        st.sectors = Self::calc_sectors(file_size, st.offset, 0, st.block_size);
        st.flags = (st.flags & !LO_FLAGS_AUTOCLEAR) | (flags & LO_FLAGS_AUTOCLEAR);
        if info.lo_name[0] != 0 {
            st.file_name = info.lo_name;
            st.file_name[LO_NAME_SIZE - 1] = 0;
        }
        Ok(())
    }

    /// 原子执行 `LOOP_CONFIGURE`：校验全部 64 字节 `__reserved`、已知标志位与块大小后再一次性绑定。
    pub fn configure(
        &self,
        backing: Arc<OpenFileDescription>,
        backing_ro: bool,
        read_only: bool,
        name: &str,
        cfg: &LoopConfig,
    ) -> Result<(), FsError> {
        cfg.validate_params()?;
        let file_size = backing.stat()?.size;
        let mut st = self.inner.lock();
        if st.backing.is_some() {
            return Err(FsError::Busy);
        }
        let effective_ro = backing_ro || read_only;
        let block_size = if cfg.block_size != 0 {
            cfg.block_size
        } else {
            BLOCK_SIZE as u32
        };
        st.backing = Some(backing);
        st.offset = cfg.info.lo_offset;
        st.sizelimit = cfg.info.lo_sizelimit;
        st.block_size = block_size;
        st.sectors = Self::calc_sectors(file_size, st.offset, st.sizelimit, block_size);
        st.flags = cfg.info.lo_flags | if effective_ro { LO_FLAGS_READ_ONLY } else { 0 };
        st.file_name = if cfg.info.lo_file_name[0] != 0 {
            let mut n = cfg.info.lo_file_name;
            n[LO_NAME_SIZE - 1] = 0;
            n
        } else {
            encode_name64(name)
        };
        st.backing_ro = backing_ro;
        st.bind_gen = st.bind_gen.wrapping_add(1);
        Ok(())
    }

    fn calc_sectors(file_size: u64, offset: u64, sizelimit: u64, block_size: u32) -> u64 {
        let avail = file_size.saturating_sub(offset);
        let bytes = if sizelimit > 0 {
            avail.min(sizelimit)
        } else {
            avail
        };
        let bsz = u64::from(block_size.max(BLOCK_SIZE as u32));
        ((bytes / bsz) * bsz) / BLOCK_SIZE as u64
    }
}

impl SharedBlockDevice for LoopDevice {
    fn read_only(&self) -> bool {
        self.inner.lock().flags & LO_FLAGS_READ_ONLY != 0
    }

    fn block_count(&self) -> u64 {
        self.inner.lock().sectors
    }

    fn read_block(&self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        if buffer.len() != BLOCK_SIZE {
            return Err(BlockError::InvalidBufferLength);
        }
        let (backing, offset, total_blocks) = {
            let st = self.inner.lock();
            let Some(ref b) = st.backing else {
                return Err(BlockError::OutOfBounds);
            };
            (b.clone(), st.offset, st.sectors)
        };
        if block >= total_blocks {
            return Err(BlockError::OutOfBounds);
        }
        let base = offset
            .checked_add(
                block
                    .checked_mul(BLOCK_SIZE as u64)
                    .ok_or(BlockError::OutOfBounds)?,
            )
            .ok_or(BlockError::OutOfBounds)?;
        buffer.fill(0);
        let mut done = 0usize;
        while done < BLOCK_SIZE {
            let n = backing
                .read_at(base + done as u64, &mut buffer[done..])
                .map_err(|_| BlockError::Io)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(())
    }

    fn write_block(&self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if buffer.len() != BLOCK_SIZE {
            return Err(BlockError::InvalidBufferLength);
        }
        let (backing, offset, total_blocks, read_only) = {
            let st = self.inner.lock();
            let Some(ref b) = st.backing else {
                return Err(BlockError::OutOfBounds);
            };
            (
                b.clone(),
                st.offset,
                st.sectors,
                st.flags & LO_FLAGS_READ_ONLY != 0,
            )
        };
        if read_only {
            return Err(BlockError::Io);
        }
        if block >= total_blocks {
            return Err(BlockError::OutOfBounds);
        }
        let base = offset
            .checked_add(
                block
                    .checked_mul(BLOCK_SIZE as u64)
                    .ok_or(BlockError::OutOfBounds)?,
            )
            .ok_or(BlockError::OutOfBounds)?;
        let mut done = 0usize;
        while done < BLOCK_SIZE {
            let n = backing
                .write_at(base + done as u64, &buffer[done..])
                .map_err(|_| BlockError::Io)?;
            if n == 0 {
                return Err(BlockError::Io);
            }
            done += n;
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), BlockError> {
        let backing = self.inner.lock().backing.clone();
        if let Some(b) = backing {
            match b.sync() {
                Ok(()) | Err(FsError::Unsupported) => Ok(()),
                Err(_) => Err(BlockError::Io),
            }
        } else {
            Ok(())
        }
    }
}

/// `/dev/loop-control` 控制器：管理已注册的 `/dev/loop<n>` 实例表。
pub struct LoopControl {
    devices: Mutex<BTreeMap<u32, Arc<LoopDevice>>>,
}

impl LoopControl {
    pub fn new() -> Self {
        let mut map = BTreeMap::new();
        for nr in 0..DEFAULT_LOOP_DEVS {
            map.insert(nr, Arc::new(LoopDevice::new(nr)));
        }
        Self {
            devices: Mutex::new(map),
        }
    }

    pub fn get(&self, nr: u32) -> Option<Arc<LoopDevice>> {
        self.devices.lock().get(&nr).cloned()
    }

    pub fn list(&self) -> Vec<u32> {
        self.devices.lock().keys().copied().collect()
    }

    pub fn ctl_add(&self, nr: u32) -> Result<u32, FsError> {
        if nr >= MAX_LOOP_DEVS {
            return Err(FsError::InvalidInput);
        }
        let mut map = self.devices.lock();
        match map.entry(nr) {
            alloc::collections::btree_map::Entry::Occupied(_) => Err(FsError::AlreadyExists),
            alloc::collections::btree_map::Entry::Vacant(e) => {
                e.insert(Arc::new(LoopDevice::new(nr)));
                Ok(nr)
            }
        }
    }

    pub fn ctl_remove(
        &self,
        nr: u32,
        is_busy: impl Fn(u32, usize) -> bool,
    ) -> Result<usize, FsError> {
        let mut map = self.devices.lock();
        let dev = map.get(&nr).ok_or(FsError::NoDevice)?;
        let key = dev.dev_key();
        if dev.is_bound() || is_busy(nr, key) {
            return Err(FsError::Busy);
        }
        map.remove(&nr);
        Ok(key)
    }

    pub fn ctl_get_free(&self, is_busy: impl Fn(u32, usize) -> bool) -> Result<u32, FsError> {
        let mut map = self.devices.lock();
        for (&nr, dev) in map.iter() {
            if !dev.is_bound() && !is_busy(nr, dev.dev_key()) {
                return Ok(nr);
            }
        }
        for nr in 0..MAX_LOOP_DEVS {
            if let alloc::collections::btree_map::Entry::Vacant(e) = map.entry(nr) {
                e.insert(Arc::new(LoopDevice::new(nr)));
                return Ok(nr);
            }
        }
        Err(FsError::NoSpace)
    }
}

impl Default for LoopControl {
    fn default() -> Self {
        Self::new()
    }
}

fn encode_name64(name: &str) -> [u8; LO_NAME_SIZE] {
    let mut out = [0u8; LO_NAME_SIZE];
    let bytes = name.as_bytes();
    let len = bytes.len().min(LO_NAME_SIZE - 1);
    out[..len].copy_from_slice(&bytes[..len]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::ArcBlockDevice;
    use crate::fs::{DevFs, Ext4Fs, FsClock, NullConsole, OpenFlags, TmpFs, Vfs};

    #[test]
    fn loop_device_backing_offset_ro_and_ext4_mount_roundtrip() {
        let clock = FsClock::new(|| (1_700_000_000, 0));
        let vfs = Vfs::new(Arc::new(TmpFs::with_clock(1, clock)));
        let backing = vfs
            .open("/", "/disk.img", OpenFlags::RDWR | OpenFlags::CREAT, 0o600)
            .unwrap();
        // 预分配 32 MiB 稀疏镜像文件供 Ext4 格式化与挂载。
        backing.truncate(32 * 1024 * 1024).unwrap();

        let ctl = LoopControl::new();
        let nr = ctl.ctl_get_free(|_, _| false).unwrap();
        assert_eq!(nr, 0);
        let loop0 = ctl.get(nr).unwrap();
        assert_eq!(loop0.block_count(), 0);
        assert_eq!(loop0.clear_fd(), Err(FsError::NoDevice));

        // LoopConfig 校验：非零 reserved、LO_FLAGS_PARTSCAN 与未知 lo_flags 必须拒绝 InvalidInput。
        let mut bad_cfg = LoopConfig::default();
        bad_cfg.reserved[7] = 1;
        assert_eq!(
            loop0.configure(backing.clone(), false, false, "/disk.img", &bad_cfg),
            Err(FsError::InvalidInput)
        );
        let mut bad_flag_cfg = LoopConfig::default();
        bad_flag_cfg.info.lo_flags = 0x80;
        assert_eq!(
            loop0.configure(backing.clone(), false, false, "/disk.img", &bad_flag_cfg),
            Err(FsError::InvalidInput)
        );
        let mut partscan_cfg = LoopConfig::default();
        partscan_cfg.info.lo_flags = LO_FLAGS_PARTSCAN;
        assert_eq!(
            loop0.configure(backing.clone(), false, false, "/disk.img", &partscan_cfg),
            Err(FsError::InvalidInput)
        );
        assert!(!loop0.is_bound());
        // 未绑定时 set_status64 / set_block_size 须先返回 NoDevice(ENXIO) 而非 InvalidInput。
        let mut bad_status = LoopInfo64::default();
        bad_status.lo_encrypt_type = 1;
        assert_eq!(
            loop0.set_status64(&bad_status, false),
            Err(FsError::NoDevice)
        );
        assert_eq!(loop0.set_block_size(123), Err(FsError::NoDevice));

        loop0
            .set_fd(backing.clone(), false, true, "/disk.img")
            .unwrap();
        // 仅因 loop fd O_RDONLY 导致的只读，允许后续切回可写（backing 本身可写）。
        assert!(loop0.read_only());
        loop0.set_read_only(false).unwrap();
        assert!(!loop0.read_only());
        assert_eq!(loop0.block_count(), 32 * 1024 * 1024 / BLOCK_SIZE as u64);
        assert_eq!(
            loop0.set_fd(backing.clone(), false, false, "/disk.img"),
            Err(FsError::Busy)
        );
        assert_eq!(ctl.ctl_remove(0, |_, _| false), Err(FsError::Busy));

        // 格式化、写入、卸载并通过同一回环设备重挂载读回。
        let shared: Arc<dyn SharedBlockDevice> = loop0.clone();
        let dev = Ext4Fs::format(ArcBlockDevice(shared.clone())).unwrap();
        let mut ext4 = Ext4Fs::mount_with_clock(dev, clock, false).unwrap();
        ext4.write_file_all("/hello.txt", b"loop-ext4-ok").unwrap();
        ext4.unmount().unwrap();

        let mut ext4_ro = Ext4Fs::mount_readonly(ArcBlockDevice(shared)).unwrap();
        assert_eq!(
            ext4_ro.read_file_all("/hello.txt").unwrap(),
            b"loop-ext4-ok"
        );
        ext4_ro.unmount().unwrap();

        // 测试 offset / sizelimit / block_size 对齐 / lo_rdevice == 0 / 挂载态拒绝改 offset。
        let mut info = loop0.get_status64().unwrap();
        assert_eq!(info.lo_rdevice, 0);
        info.lo_offset = 4096;
        info.lo_sizelimit = 1536;
        assert_eq!(loop0.set_status64(&info, true), Err(FsError::Busy));
        loop0.set_status64(&info, false).unwrap();
        loop0.set_block_size(1024).unwrap();
        // 1536 按 1024 向下对齐为 1024 字节 = 2 个 512B 扇区。
        assert_eq!(loop0.block_count(), 2);
        // 旧版 32 位 set_status32 须清零 sizelimit。
        let mut info32 = loop0.get_status32().unwrap();
        assert_eq!(info32.lo_rdevice, 0);
        info32.lo_offset = 4096;
        loop0.set_status32(&info32, false).unwrap();
        assert_eq!(loop0.get_status64().unwrap().lo_sizelimit, 0);

        loop0.set_read_only(true).unwrap();
        assert!(loop0.read_only());
        assert_eq!(
            loop0.write_block(0, &[0u8; BLOCK_SIZE]),
            Err(BlockError::Io)
        );

        loop0.clear_fd().unwrap();
        assert_eq!(loop0.block_count(), 0);
        ctl.ctl_remove(0, |_, _| false).unwrap();
        assert!(ctl.get(0).is_none());
        assert_eq!(ctl.ctl_add(0).unwrap(), 0);
    }

    #[test]
    fn loop_autoclear_runs_on_close_or_after_umount_without_deadlock() {
        let clock = FsClock::new(|| (1_700_000_000, 0));
        let vfs = Vfs::with_clock(Arc::new(TmpFs::with_clock(1, clock)), clock);
        vfs.mount("/dev", Arc::new(DevFs::new(Arc::new(NullConsole))))
            .unwrap();
        vfs.mkdir("/", "/mnt", 0o755).unwrap();
        let img = vfs
            .open("/", "/auto.img", OpenFlags::RDWR | OpenFlags::CREAT, 0o600)
            .unwrap();
        img.truncate(32 * 1024 * 1024).unwrap();

        let loop_fd = vfs.open("/", "/dev/loop0", OpenFlags::RDWR, 0).unwrap();
        let loop0 = loop_fd.loop_device().unwrap();
        let mut cfg = LoopConfig::default();
        cfg.info.lo_flags = LO_FLAGS_AUTOCLEAR;
        loop0
            .configure(img.clone(), false, false, "/auto.img", &cfg)
            .unwrap();
        vfs.register_loop_autoclear(loop_fd.identity().0, loop_fd.identity().1, &loop0);

        // 格式化后通过 mount_device_as 挂载，再先关闭 loop_fd（挂载期间不得解绑），最后 umount 自动解绑。
        let shared: Arc<dyn SharedBlockDevice> = loop0.clone();
        let dev = Ext4Fs::format(ArcBlockDevice(shared.clone())).unwrap();
        let ext4 = Arc::new(crate::fs::Ext4Filesystem::new(
            Ext4Fs::mount_with_clock(dev, clock, false).unwrap(),
        ));
        vfs.mount_existing_with_flags_as(
            "/",
            "/mnt",
            Some(loop0.dev_key()),
            false,
            false,
            || Ok(ext4),
            &crate::fs::FsCreds::root(),
        )
        .unwrap();

        drop(loop_fd);
        assert!(loop0.is_bound()); // 仍被挂载，不能提前解绑

        vfs.umount("/mnt").unwrap();
        assert!(!loop0.is_bound()); // 卸载后自动解绑，且不触发 op_lock 死锁
    }

    #[test]
    fn loop_implicit_unmount_failure_keeps_backing_until_retry_succeeds() {
        use core::sync::atomic::{AtomicBool, Ordering};

        struct FailOnceUnmountFs {
            inner: TmpFs,
            fail: Arc<AtomicBool>,
        }

        impl crate::fs::Filesystem for FailOnceUnmountFs {
            fn name(&self) -> &'static str {
                self.inner.name()
            }
            fn root_inode(&self) -> u64 {
                self.inner.root_inode()
            }
            fn stat(&self, ino: u64) -> Result<crate::fs::Metadata, FsError> {
                self.inner.stat(ino)
            }
            fn lookup(
                &self,
                parent: u64,
                name: &str,
            ) -> Result<Option<crate::fs::Metadata>, FsError> {
                self.inner.lookup(parent, name)
            }
            fn read_dir(&self, dir_ino: u64) -> Result<Vec<crate::fs::DirEntry>, FsError> {
                self.inner.read_dir(dir_ino)
            }
            fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
                self.inner.read_at(ino, offset, buf)
            }
            fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
                self.inner.write_at(ino, offset, data)
            }
            fn truncate(&self, ino: u64, size: u64) -> Result<(), FsError> {
                self.inner.truncate(ino, size)
            }
            fn create_file(
                &self,
                parent: u64,
                name: &str,
                mode: u16,
            ) -> Result<crate::fs::Metadata, FsError> {
                self.inner.create_file(parent, name, mode)
            }
            fn create_dir(
                &self,
                parent: u64,
                name: &str,
                mode: u16,
            ) -> Result<crate::fs::Metadata, FsError> {
                self.inner.create_dir(parent, name, mode)
            }
            fn create_symlink(
                &self,
                parent: u64,
                name: &str,
                target: &str,
            ) -> Result<crate::fs::Metadata, FsError> {
                self.inner.create_symlink(parent, name, target)
            }
            fn read_symlink(&self, ino: u64) -> Result<alloc::string::String, FsError> {
                self.inner.read_symlink(ino)
            }
            fn hard_link(
                &self,
                target: u64,
                parent: u64,
                name: &str,
            ) -> Result<crate::fs::Metadata, FsError> {
                self.inner.hard_link(target, parent, name)
            }
            fn unlink(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
                self.inner.unlink(parent, name)
            }
            fn rmdir(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
                self.inner.rmdir(parent, name)
            }
            fn reap_unlinked(&self, ino: u64) -> Result<(), FsError> {
                self.inner.reap_unlinked(ino)
            }
            fn rename(
                &self,
                old_parent: u64,
                old_name: &str,
                new_parent: u64,
                new_name: &str,
            ) -> Result<Option<(u64, bool)>, FsError> {
                self.inner
                    .rename(old_parent, old_name, new_parent, new_name)
            }
            fn sync(&self) -> Result<(), FsError> {
                self.inner.sync()
            }
            fn unmount(&self) -> Result<(), FsError> {
                if self.fail.load(Ordering::Relaxed) {
                    Err(FsError::Io)
                } else {
                    self.inner.unmount()
                }
            }
        }

        let clock = FsClock::new(|| (1_700_000_000, 0));
        let vfs = Vfs::with_clock(Arc::new(TmpFs::with_clock(1, clock)), clock);
        vfs.mount("/dev", Arc::new(DevFs::new(Arc::new(NullConsole))))
            .unwrap();
        vfs.mkdir("/", "/mnt", 0o755).unwrap();
        let img = vfs
            .open("/", "/retry.img", OpenFlags::RDWR | OpenFlags::CREAT, 0o600)
            .unwrap();
        img.truncate(4096).unwrap();

        let loop_fd = vfs.open("/", "/dev/loop0", OpenFlags::RDWR, 0).unwrap();
        let loop0 = loop_fd.loop_device().unwrap();
        let mut cfg = LoopConfig::default();
        cfg.info.lo_flags = LO_FLAGS_AUTOCLEAR;
        loop0
            .configure(img.clone(), false, false, "/retry.img", &cfg)
            .unwrap();
        vfs.register_loop_autoclear(loop_fd.identity().0, loop_fd.identity().1, &loop0);

        // 在独立子命名空间挂载，并在关闭 loop_fd 后直接销毁子命名空间触发隐式 Mount::drop。
        let fail = Arc::new(AtomicBool::new(true));
        let child_ns = vfs.clone_namespace();
        let fs = Arc::new(FailOnceUnmountFs {
            inner: TmpFs::with_clock(99, clock),
            fail: fail.clone(),
        });
        child_ns
            .mount_existing_with_flags_as(
                "/",
                "/mnt",
                Some(loop0.dev_key()),
                false,
                false,
                || Ok(fs),
                &crate::fs::FsCreds::root(),
            )
            .unwrap();
        drop(loop_fd);
        drop(child_ns);

        // 隐式卸载返回 I/O 错误时：不得提前解绑底层文件，且设备仍登记为占用直到重试成功。
        assert!(loop0.is_bound());
        assert!(vfs.is_backing_dev_mounted(loop0.dev_key()));
        assert_eq!(vfs.sync_all(), Err(FsError::Io));
        assert!(loop0.is_bound());
        assert!(vfs.is_backing_dev_mounted(loop0.dev_key()));

        // I/O 恢复后重试 sync_all()：完成延迟卸载、释放设备占用并自动解绑 AUTOCLEAR。
        fail.store(false, Ordering::Relaxed);
        vfs.sync_all().unwrap();
        assert!(!vfs.is_backing_dev_mounted(loop0.dev_key()));
        assert!(!loop0.is_bound());
    }
}
