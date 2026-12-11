//! EXT4-001：基于统一 `BlockDevice` 与 `rsext4` 的可读写 Ext4 文件系统后端（架构无关）。

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use rsext4::{
    BlockIo, Clock, DeviceCapabilities, DeviceGeometry, DeviceNumber, DirectoryCursor,
    DirectoryEntryType, Ext4, Ext4Error, Ext4Result, Ext4Timestamp, FileName, FilePermissions,
    InodeInfo, InodeNumber, MkfsOptions, MountOptions, MountServices, MountedServices,
    MutationContext, NoopObserver, PreallocationOptions, RangeOperation, RenameOptions, SectorId,
    SpecialInodeKind, UnlinkOutcome,
};
use rsext4::{InodeMetadataUpdate, endian::DiskFormat, superblock::Ext4Superblock};

use crate::block::{BLOCK_SIZE, BlockDevice, BlockError};
use crate::fs::{
    error::FsError,
    vfs::{FileTime, FsCreds, FsStats},
};

/// POSIX 符号链接最大解析层数（超过返回 `TooManySymlinks` / `ELOOP`）。
const MAX_SYMLINK_DEPTH: usize = 40;
/// 单次 `read_directory` 批处理上限。
const READDIR_BATCH: usize = 64;

/// Ext4 节点类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ext4NodeKind {
    RegularFile,
    Directory,
    Symlink,
    CharDevice,
    BlockDevice,
    Fifo,
    Socket,
    Unknown,
}

impl From<DirectoryEntryType> for Ext4NodeKind {
    fn from(ty: DirectoryEntryType) -> Self {
        match ty {
            DirectoryEntryType::RegularFile => Self::RegularFile,
            DirectoryEntryType::Directory => Self::Directory,
            DirectoryEntryType::Symlink => Self::Symlink,
            DirectoryEntryType::CharacterDevice => Self::CharDevice,
            DirectoryEntryType::BlockDevice => Self::BlockDevice,
            DirectoryEntryType::Fifo => Self::Fifo,
            DirectoryEntryType::Socket => Self::Socket,
            DirectoryEntryType::Unknown => Self::Unknown,
        }
    }
}

/// Ext4 节点元数据快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ext4Stat {
    pub ino: u32,
    pub kind: Ext4NodeKind,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u16,
    pub size: u64,
    pub blocks: u64,
    pub atime: u32,
    pub mtime: u32,
    pub ctime: u32,
}

impl From<InodeInfo> for Ext4Stat {
    fn from(info: InodeInfo) -> Self {
        Self {
            ino: info.number.raw(),
            kind: info.file_type().into(),
            mode: info.mode,
            uid: info.uid,
            gid: info.gid,
            nlink: info.links,
            size: info.size,
            blocks: info.blocks,
            atime: info.atime,
            mtime: info.mtime,
            ctime: info.ctime,
        }
    }
}

/// Ext4 目录项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ext4DirEntry {
    pub ino: u32,
    pub kind: Ext4NodeKind,
    pub name: String,
}

/// `unlink` / `rmdir` / `rename` 替换结果的孤儿 inode 回收提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ext4UnlinkOutcome {
    pub ino: u32,
    pub remaining_links: u16,
}

impl Ext4UnlinkOutcome {
    pub const fn requires_reap(self) -> bool {
        self.remaining_links == 0
    }
}

impl From<UnlinkOutcome> for Ext4UnlinkOutcome {
    fn from(outcome: UnlinkOutcome) -> Self {
        Self {
            ino: outcome.inode.raw(),
            remaining_links: outcome.remaining_links,
        }
    }
}

/// 块读写计数（供记账与测试验证）。
#[derive(Debug, Default)]
struct IoCounters {
    sectors_read: AtomicU64,
    sectors_written: AtomicU64,
}

/// 将 FocOS 统一 `BlockDevice` 适配为 `rsext4::BlockIo`。
pub struct BlockDeviceIo<D: BlockDevice> {
    device: D,
    read_only: bool,
    supports_flush: bool,
    counters: Arc<IoCounters>,
}

impl<D: BlockDevice> BlockDeviceIo<D> {
    fn new(device: D, read_only: bool, supports_flush: bool, counters: Arc<IoCounters>) -> Self {
        Self {
            device,
            read_only,
            supports_flush,
            counters,
        }
    }

    pub fn into_inner(self) -> D {
        self.device
    }
}

fn map_block_error(err: BlockError) -> Ext4Error {
    match err {
        BlockError::InvalidBufferLength | BlockError::OutOfBounds | BlockError::InvalidCapacity => {
            Ext4Error::invalid_input()
        }
        BlockError::Io => Ext4Error::io(),
        BlockError::Unsupported => Ext4Error::unsupported(),
    }
}

impl<D: BlockDevice> BlockIo for BlockDeviceIo<D> {
    fn write(&mut self, buffer: &[u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        if self.read_only {
            return Err(Ext4Error::read_only());
        }
        let expected = (count as usize)
            .checked_mul(BLOCK_SIZE)
            .ok_or_else(Ext4Error::overflow)?;
        if buffer.len() != expected {
            return Err(Ext4Error::invalid_input());
        }
        for i in 0..u64::from(count) {
            let block = sector
                .raw()
                .checked_add(i)
                .ok_or_else(Ext4Error::overflow)?;
            let start = (i as usize) * BLOCK_SIZE;
            self.device
                .write_block(block, &buffer[start..start + BLOCK_SIZE])
                .map_err(map_block_error)?;
            self.counters
                .sectors_written
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    fn read(&mut self, buffer: &mut [u8], sector: SectorId, count: u32) -> Ext4Result<()> {
        let expected = (count as usize)
            .checked_mul(BLOCK_SIZE)
            .ok_or_else(Ext4Error::overflow)?;
        if buffer.len() != expected {
            return Err(Ext4Error::invalid_input());
        }
        for i in 0..u64::from(count) {
            let block = sector
                .raw()
                .checked_add(i)
                .ok_or_else(Ext4Error::overflow)?;
            let start = (i as usize) * BLOCK_SIZE;
            self.device
                .read_block(block, &mut buffer[start..start + BLOCK_SIZE])
                .map_err(map_block_error)?;
            self.counters.sectors_read.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    fn geometry(&self) -> DeviceGeometry {
        DeviceGeometry::new(BLOCK_SIZE as u32, self.device.block_count())
    }

    fn capabilities(&self) -> DeviceCapabilities {
        DeviceCapabilities {
            read_only: self.read_only,
            flush: self.supports_flush,
            barrier: false,
            fua: false,
            discard: false,
        }
    }

    fn flush(&mut self) -> Ext4Result<()> {
        self.device.flush().map_err(map_block_error)
    }
}

/// 平台无关时钟适配（可注入自定义 `(秒, 纳秒)` 时间函数，默认返回 Unix epoch）。
#[derive(Clone, Copy)]
pub struct FsClock {
    now_timespec: fn() -> (i64, u32),
}

impl FsClock {
    pub const fn new(now_timespec: fn() -> (i64, u32)) -> Self {
        Self { now_timespec }
    }

    pub fn now_sec_ns(&self) -> (i64, u32) {
        (self.now_timespec)()
    }
}

impl Default for FsClock {
    fn default() -> Self {
        Self {
            now_timespec: || (0, 0),
        }
    }
}

impl Clock for FsClock {
    fn now(&self) -> Ext4Result<Ext4Timestamp> {
        let (sec, nsec) = (self.now_timespec)();
        Ok(Ext4Timestamp::new(sec, nsec))
    }
}

type MountedExt4<D> = Ext4<BlockDeviceIo<D>, MountedServices<(), NoopObserver, ()>>;

/// 已挂载的可读写/只读 Ext4 文件系统实例。
pub struct Ext4Fs<D: BlockDevice> {
    inner: MountedExt4<D>,
    clock: FsClock,
    reserved_blocks: u64,
    counters: Arc<IoCounters>,
    read_only: bool,
}

impl<D: BlockDevice> Ext4Fs<D> {
    /// 将空白块设备格式化为标准 4 KiB 块 Ext4 文件系统并返回设备所有权。
    pub fn format(mut device: D) -> Result<D, FsError> {
        let supports_flush = probe_flush(&mut device)?;
        let io = BlockDeviceIo::new(
            device,
            false,
            supports_flush,
            Arc::new(IoCounters::default()),
        );
        let io = rsext4::format(io, FsClock::default(), MkfsOptions::default())?;
        Ok(io.into_inner())
    }

    /// 以可读写模式挂载 Ext4 文件系统（必要时自动重放日志）。
    pub fn mount(device: D) -> Result<Self, FsError> {
        Self::mount_with_clock(device, FsClock::default(), false)
    }

    /// 以只读模式挂载 Ext4 文件系统（不修改磁盘）。
    pub fn mount_readonly(device: D) -> Result<Self, FsError> {
        Self::mount_with_clock(device, FsClock::default(), true)
    }

    /// 指定时钟源挂载 Ext4 文件系统。
    pub fn mount_with_clock(
        mut device: D,
        clock: FsClock,
        read_only: bool,
    ) -> Result<Self, FsError> {
        let supports_flush = if read_only {
            false
        } else {
            probe_flush(&mut device)?
        };
        // rsext4 的 statfs 提供动态自由块数。保留块配额取自主超级块，挂载期间保持不变。
        let mut superblock = [0u8; 1024];
        for (i, sector) in superblock
            .as_chunks_mut::<BLOCK_SIZE>()
            .0
            .iter_mut()
            .enumerate()
        {
            device.read_block(2 + i as u64, sector)?;
        }
        let reserved_blocks = Ext4Superblock::from_disk_bytes(&superblock).reserved_blocks_count();
        let counters = Arc::new(IoCounters::default());
        let io = BlockDeviceIo::new(device, read_only, supports_flush, counters.clone());
        let services = MountServices::new(clock, (), NoopObserver);
        let options = if read_only {
            MountOptions::read_only_no_journal_replay()
        } else {
            MountOptions::read_write()
        };
        let inner = Ext4::mount(io, services, options)?;
        Ok(Self {
            inner,
            clock,
            reserved_blocks,
            counters,
            read_only,
        })
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn stats(&self, id: u64) -> FsStats {
        let stats = self.inner.statfs();
        FsStats {
            magic: 0xef53,
            block_size: stats.block_size,
            blocks: stats.total_blocks,
            free: stats.free_blocks,
            available: stats.free_blocks.saturating_sub(self.reserved_blocks),
            inodes: u64::from(stats.total_inodes),
            free_inodes: u64::from(stats.free_inodes),
            id,
            read_only: self.read_only,
            nosuid: false,
        }
    }

    pub fn set_times(&mut self, ino: u32, times: [FileTime; 2]) -> Result<(), FsError> {
        let now = if times.contains(&FileTime::Now) {
            Some(u32::try_from(self.clock.now()?.sec).map_err(|_| FsError::InvalidInput)?)
        } else {
            None
        };
        let atime = match times[0] {
            FileTime::Omit => None,
            FileTime::Now => now.map(|s| Ext4Timestamp::new(i64::from(s), 0)),
            FileTime::Set(s) => {
                let s = u32::try_from(s).map_err(|_| FsError::Overflow)?;
                Some(Ext4Timestamp::new(i64::from(s), 0))
            }
        };
        let mtime = match times[1] {
            FileTime::Omit => None,
            FileTime::Now => now.map(|s| Ext4Timestamp::new(i64::from(s), 0)),
            FileTime::Set(s) => {
                let s = u32::try_from(s).map_err(|_| FsError::Overflow)?;
                Some(Ext4Timestamp::new(i64::from(s), 0))
            }
        };
        self.inner.update_inode_metadata(
            inode_num(ino)?,
            InodeMetadataUpdate {
                atime,
                mtime,
                ..Default::default()
            },
        )?;
        Ok(())
    }

    pub fn set_mode(&mut self, ino: u32, mode: u16) -> Result<(), FsError> {
        let perms = FilePermissions::new(mode & 0o7777)?;
        self.inner.update_inode_metadata(
            inode_num(ino)?,
            InodeMetadataUpdate {
                permissions: Some(perms),
                ..Default::default()
            },
        )?;
        Ok(())
    }

    pub fn set_owner(
        &mut self,
        ino: u32,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Result<(), FsError> {
        self.set_owner_as(ino, uid, gid, &FsCreds::root())
    }

    pub fn set_owner_as(
        &mut self,
        ino: u32,
        uid: Option<u32>,
        gid: Option<u32>,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let num = inode_num(ino)?;
        let current = self.inner.inode(num)?;
        let orig_mode = current.mode & 0o7777;
        let target_mode = if Ext4NodeKind::from(current.file_type()) == Ext4NodeKind::RegularFile {
            creds.mode_without_setid(orig_mode, current.gid)
        } else {
            orig_mode
        };
        if uid.is_none() && gid.is_none() {
            if target_mode != orig_mode {
                self.set_mode(ino, target_mode)?;
            }
            return Ok(());
        }
        let new_uid = uid.unwrap_or(current.uid);
        let new_gid = gid.unwrap_or(current.gid);
        let updated = self.inner.update_inode_metadata(
            num,
            InodeMetadataUpdate {
                owner: Some((new_uid, new_gid)),
                ..Default::default()
            },
        )?;
        // rsext4 在更新 owner 时会无条件清除 S_ISUID|S_ISGID；若按 POSIX 应保留（如无组执行位或目录），恢复目标 mode。
        if updated.mode & 0o7777 != target_mode {
            self.set_mode(ino, target_mode)?;
        }
        Ok(())
    }

    pub fn init_owner(&mut self, ino: u32, uid: u32, gid: u32) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let num = inode_num(ino)?;
        let orig_mode = self.inner.inode(num)?.mode & 0o7777;
        let updated = self.inner.update_inode_metadata(
            num,
            InodeMetadataUpdate {
                owner: Some((uid, gid)),
                ..Default::default()
            },
        )?;
        if updated.mode & 0o7777 != orig_mode {
            self.set_mode(ino, orig_mode)?;
        }
        Ok(())
    }

    pub fn sectors_read(&self) -> u64 {
        self.counters.sectors_read.load(Ordering::Relaxed)
    }

    pub fn sectors_written(&self) -> u64 {
        self.counters.sectors_written.load(Ordering::Relaxed)
    }

    pub fn root_inode(&self) -> u32 {
        self.inner.root_inode().raw()
    }

    pub fn stat(&mut self, ino: u32) -> Result<Ext4Stat, FsError> {
        let info = self.inner.inode(inode_num(ino)?)?;
        Ok(info.into())
    }

    pub fn lookup(&mut self, parent: u32, name: &str) -> Result<Option<Ext4Stat>, FsError> {
        let fname = FileName::new(name.as_bytes())?;
        Ok(self
            .inner
            .lookup_child(inode_num(parent)?, fname)?
            .map(Into::into))
    }

    pub fn read_dir(&mut self, dir_ino: u32) -> Result<Vec<Ext4DirEntry>, FsError> {
        let dir = inode_num(dir_ino)?;
        let mut reader = self.inner.open_directory_reader(dir)?;
        let mut cursor = DirectoryCursor::Start;
        let mut out = Vec::new();
        loop {
            let batch =
                self.inner
                    .read_directory_with_reader(&mut reader, cursor, READDIR_BATCH)?;
            if batch.is_empty() {
                break;
            }
            for entry in batch {
                cursor = entry.next_cursor;
                let name = String::from_utf8(entry.name).map_err(|_| FsError::Unsupported)?;
                out.push(Ext4DirEntry {
                    ino: entry.inode.raw(),
                    kind: entry.file_type.into(),
                    name,
                });
            }
            if cursor == DirectoryCursor::End {
                break;
            }
        }
        Ok(out)
    }

    pub fn read_at(&mut self, ino: u32, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        Ok(self.inner.read_inode(inode_num(ino)?, offset, buf)?)
    }

    pub fn write_at(&mut self, ino: u32, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        let num = inode_num(ino)?;
        let mode = self.inner.inode(num)?.mode & 0o7777;
        self.inner.write_inode(num, offset, data)?;
        self.restore_setid_mode(ino, mode)?;
        Ok(data.len())
    }

    pub fn truncate(&mut self, ino: u32, size: u64) -> Result<(), FsError> {
        let num = inode_num(ino)?;
        let mode = self.inner.inode(num)?.mode & 0o7777;
        self.inner.truncate_inode(num, size)?;
        self.restore_setid_mode(ino, mode)
    }

    pub fn fallocate(&mut self, ino: u32, mode: u32, offset: u64, len: u64) -> Result<(), FsError> {
        const FALLOC_FL_KEEP_SIZE: u32 = 1;
        const FALLOC_FL_PUNCH_HOLE: u32 = 2;
        let num = inode_num(ino)?;
        let saved_mode = self.inner.inode(num)?.mode & 0o7777;
        let op = match mode {
            0 => RangeOperation::Allocate(PreallocationOptions::EXTEND_SIZE),
            m if m == (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE) => RangeOperation::PunchHole,
            _ => return Err(FsError::Unsupported),
        };
        self.inner.operate_inode_range(num, offset, len, op)?;
        self.restore_setid_mode(ino, saved_mode)
    }

    // rsext4 修改内容时按自身规则清除 set-ID 位。恢复后由 VFS 按调用者凭据决定。
    fn restore_setid_mode(&mut self, ino: u32, mode: u16) -> Result<(), FsError> {
        if mode & 0o6000 != 0 && self.inner.inode(inode_num(ino)?)?.mode & 0o7777 != mode {
            self.set_mode(ino, mode)?;
        }
        Ok(())
    }

    pub fn create_file(&mut self, parent: u32, name: &str, mode: u16) -> Result<Ext4Stat, FsError> {
        let fname = FileName::new(name.as_bytes())?;
        let perms = FilePermissions::new(mode & 0o7777)?;
        let info = self.inner.create_regular_file(
            default_mutation_ctx(),
            inode_num(parent)?,
            fname,
            perms,
        )?;
        Ok(info.into())
    }

    pub fn create_special(
        &mut self,
        parent: u32,
        name: &str,
        kind: Ext4NodeKind,
        mode: u16,
    ) -> Result<Ext4Stat, FsError> {
        let fname = FileName::new(name.as_bytes())?;
        let perms = FilePermissions::new(mode & 0o7777)?;
        let special = match kind {
            Ext4NodeKind::Fifo => SpecialInodeKind::Fifo,
            Ext4NodeKind::Socket => SpecialInodeKind::Socket,
            Ext4NodeKind::CharDevice => SpecialInodeKind::CharacterDevice(DeviceNumber::ZERO),
            Ext4NodeKind::BlockDevice => SpecialInodeKind::BlockDevice(DeviceNumber::ZERO),
            _ => return Err(FsError::InvalidInput),
        };
        let info = self.inner.create_special_inode(
            default_mutation_ctx(),
            inode_num(parent)?,
            fname,
            perms,
            special,
        )?;
        Ok(info.into())
    }

    pub fn create_dir(&mut self, parent: u32, name: &str, mode: u16) -> Result<Ext4Stat, FsError> {
        let fname = FileName::new(name.as_bytes())?;
        let perms = FilePermissions::new(mode & 0o7777)?;
        let info = self.inner.create_directory(
            default_mutation_ctx(),
            inode_num(parent)?,
            fname,
            perms,
        )?;
        Ok(info.into())
    }

    pub fn create_symlink(
        &mut self,
        parent: u32,
        name: &str,
        target: &str,
    ) -> Result<Ext4Stat, FsError> {
        let fname = FileName::new(name.as_bytes())?;
        let info = self.inner.create_symlink(
            default_mutation_ctx(),
            inode_num(parent)?,
            fname,
            target.as_bytes(),
        )?;
        Ok(info.into())
    }

    pub fn read_symlink(&mut self, ino: u32) -> Result<String, FsError> {
        let stat = self.stat(ino)?;
        if stat.kind != Ext4NodeKind::Symlink {
            return Err(FsError::InvalidInput);
        }
        let len = usize::try_from(stat.size).map_err(|_| FsError::InvalidInput)?;
        let mut buf = vec![0u8; len];
        let n = self.read_at(ino, 0, &mut buf)?;
        buf.truncate(n);
        String::from_utf8(buf).map_err(|_| FsError::InvalidInput)
    }

    pub fn hard_link(&mut self, target: u32, parent: u32, name: &str) -> Result<Ext4Stat, FsError> {
        let fname = FileName::new(name.as_bytes())?;
        let info = self
            .inner
            .hard_link(inode_num(target)?, inode_num(parent)?, fname)?;
        Ok(info.into())
    }

    /// 解除目录项链接；当返回 `requires_reap() == true` 时，由调用方在所有打开引用关闭后调用 `reap_unlinked`。
    pub fn unlink(&mut self, parent: u32, name: &str) -> Result<Ext4UnlinkOutcome, FsError> {
        let fname = FileName::new(name.as_bytes())?;
        let outcome = self.inner.unlink(inode_num(parent)?, fname)?;
        Ok(outcome.into())
    }

    pub fn rmdir(&mut self, parent: u32, name: &str) -> Result<Ext4UnlinkOutcome, FsError> {
        let fname = FileName::new(name.as_bytes())?;
        let outcome = self
            .inner
            .remove_empty_directory(inode_num(parent)?, fname)?;
        Ok(outcome.into())
    }

    pub fn reap_unlinked(&mut self, ino: u32) -> Result<(), FsError> {
        self.inner.reap_unlinked_inode(inode_num(ino)?)?;
        Ok(())
    }

    pub fn rename(
        &mut self,
        old_parent: u32,
        old_name: &str,
        new_parent: u32,
        new_name: &str,
    ) -> Result<Option<Ext4UnlinkOutcome>, FsError> {
        let old_fn = FileName::new(old_name.as_bytes())?;
        let new_fn = FileName::new(new_name.as_bytes())?;
        let outcome = self.inner.rename(
            inode_num(old_parent)?,
            old_fn,
            inode_num(new_parent)?,
            new_fn,
            RenameOptions::REPLACE,
        )?;
        Ok(outcome.replaced.map(Into::into))
    }

    pub fn sync(&mut self) -> Result<(), FsError> {
        self.inner.sync()?;
        Ok(())
    }

    pub fn unmount(&mut self) -> Result<(), FsError> {
        self.inner.unmount()?;
        Ok(())
    }

    /// 解析绝对路径（支持符号链接，受 `MAX_SYMLINK_DEPTH` 限制）。
    pub fn resolve_path(
        &mut self,
        path: &str,
        follow_last_symlink: bool,
    ) -> Result<Ext4Stat, FsError> {
        self.resolve_path_inner(self.root_inode(), path, follow_last_symlink, 0)
    }

    fn resolve_path_inner(
        &mut self,
        start_dir: u32,
        path: &str,
        follow_last_symlink: bool,
        depth: usize,
    ) -> Result<Ext4Stat, FsError> {
        if depth > MAX_SYMLINK_DEPTH {
            return Err(FsError::TooManySymlinks);
        }
        if path.is_empty() {
            return Err(FsError::NotFound);
        }

        let mut cur = if path.starts_with('/') {
            self.root_inode()
        } else {
            start_dir
        };
        let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        if components.is_empty() {
            return self.stat(cur);
        }

        for (idx, comp) in components.iter().enumerate() {
            let is_last = idx + 1 == components.len();
            if *comp == "." {
                continue;
            }
            if *comp == ".." {
                if let Some(parent) = self.lookup(cur, "..")? {
                    cur = parent.ino;
                }
                continue;
            }

            let cur_stat = self.stat(cur)?;
            if cur_stat.kind != Ext4NodeKind::Directory {
                return Err(FsError::NotADirectory);
            }
            let next = self.lookup(cur, comp)?.ok_or(FsError::NotFound)?;
            if next.kind == Ext4NodeKind::Symlink && (!is_last || follow_last_symlink) {
                let target = self.read_symlink(next.ino)?;
                let resolved = self.resolve_path_inner(cur, &target, true, depth + 1)?;
                cur = resolved.ino;
            } else {
                cur = next.ino;
            }
        }
        self.stat(cur)
    }

    /// 解析绝对路径的父目录 inode 与末级文件名。
    pub fn resolve_parent_and_name(&mut self, path: &str) -> Result<(u32, String), FsError> {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(FsError::InvalidInput);
        }
        let (parent_path, name) = match trimmed.rsplit_once('/') {
            Some(("", n)) => ("/", n),
            Some((p, n)) => (p, n),
            None => return Err(FsError::InvalidInput),
        };
        if name.is_empty() || name == "." || name == ".." {
            return Err(FsError::InvalidInput);
        }
        let parent = self.resolve_path(parent_path, true)?;
        if parent.kind != Ext4NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        Ok((parent.ino, name.to_string()))
    }

    /// 读取整个常规文件（按路径，跟随符号链接）。
    pub fn read_file_all(&mut self, path: &str) -> Result<Vec<u8>, FsError> {
        if path.len() > 1 && path.ends_with('/') {
            return Err(FsError::NotADirectory);
        }
        let st = self.resolve_path(path, true)?;
        if st.kind == Ext4NodeKind::Directory {
            return Err(FsError::IsADirectory);
        }
        let len = usize::try_from(st.size).map_err(|_| FsError::NoMemory)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| FsError::NoMemory)?;
        data.resize(len, 0);
        let mut offset = 0usize;
        while offset < len {
            let n = self.read_at(st.ino, offset as u64, &mut data[offset..])?;
            if n == 0 {
                break;
            }
            offset += n;
        }
        data.truncate(offset);
        Ok(data)
    }

    /// 创建或截断覆盖写入整个常规文件。
    pub fn write_file_all(&mut self, path: &str, data: &[u8]) -> Result<Ext4Stat, FsError> {
        if path.ends_with('/') {
            return Err(FsError::NotADirectory);
        }
        let (parent, name) = self.resolve_parent_and_name(path)?;
        let st = match self.lookup(parent, &name)? {
            Some(existing) => {
                if existing.kind == Ext4NodeKind::Directory {
                    return Err(FsError::IsADirectory);
                }
                self.truncate(existing.ino, 0)?;
                existing
            }
            None => self.create_file(parent, &name, 0o644)?,
        };
        if !data.is_empty() {
            self.write_at(st.ino, 0, data)?;
        }
        self.stat(st.ino)
    }
}

fn default_mutation_ctx() -> MutationContext {
    MutationContext::new(0, 0, 0, 0)
}

fn inode_num(raw: u32) -> Result<InodeNumber, FsError> {
    InodeNumber::new(raw).map_err(|_| FsError::InvalidInput)
}

fn probe_flush<D: BlockDevice>(device: &mut D) -> Result<bool, FsError> {
    match device.flush() {
        Ok(()) => Ok(true),
        Err(BlockError::Unsupported) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::MemoryDisk;

    struct OwnedDisk {
        data: Vec<u8>,
        fail_io: bool,
    }

    impl OwnedDisk {
        fn new(size_bytes: usize) -> Self {
            assert_eq!(size_bytes % BLOCK_SIZE, 0);
            Self {
                data: vec![0u8; size_bytes],
                fail_io: false,
            }
        }
    }

    impl BlockDevice for OwnedDisk {
        fn block_count(&self) -> u64 {
            (self.data.len() / BLOCK_SIZE) as u64
        }

        fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
            if self.fail_io {
                return Err(BlockError::Io);
            }
            let mut disk = MemoryDisk::new(&mut self.data)?;
            disk.read_block(block, buffer)
        }

        fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
            if self.fail_io {
                return Err(BlockError::Io);
            }
            let mut disk = MemoryDisk::new(&mut self.data)?;
            disk.write_block(block, buffer)
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            if self.fail_io {
                return Err(BlockError::Io);
            }
            Ok(())
        }
    }

    #[test]
    fn ext4_rw_full_lifecycle_and_remount_persistence() {
        let mut backing = vec![0u8; 32 * 1024 * 1024];

        // 1. 格式化并挂载，执行创建、多块写、截断、目录、符号链接、硬链接、重命名、删除与同步。
        {
            let disk = MemoryDisk::new(&mut backing).unwrap();
            let disk = Ext4Fs::format(disk).unwrap();
            let mut fs =
                Ext4Fs::mount_with_clock(disk, FsClock::new(|| (1_700_000_000, 0)), false).unwrap();
            assert!(!fs.is_read_only());

            let root = fs.root_inode();
            let dir = fs.create_dir(root, "work", 0o755).unwrap();
            assert_eq!(dir.kind, Ext4NodeKind::Directory);
            assert_eq!(dir.mtime, 1_700_000_000);

            // 多块写入（12 KiB > 3 个 4 KiB Ext4 块）
            let mut payload = vec![0u8; 12 * 1024];
            for (i, b) in payload.iter_mut().enumerate() {
                *b = ((i * 13 + 7) & 0xff) as u8;
            }
            let f = fs.create_file(dir.ino, "data.bin", 0o644).unwrap();
            assert_eq!(fs.write_at(f.ino, 0, &payload).unwrap(), payload.len());
            assert_eq!(fs.read_file_all("/work/data.bin").unwrap(), payload);

            // 截断缩小再读回
            fs.truncate(f.ino, 5000).unwrap();
            assert_eq!(
                fs.read_file_all("/work/data.bin").unwrap(),
                &payload[..5000]
            );

            // 符号链接与路径解析
            let sym = fs
                .create_symlink(dir.ino, "sym.bin", "/work/data.bin")
                .unwrap();
            assert_eq!(sym.kind, Ext4NodeKind::Symlink);
            assert_eq!(fs.read_symlink(sym.ino).unwrap(), "/work/data.bin");
            assert_eq!(
                fs.resolve_path("/work/sym.bin", false).unwrap().kind,
                Ext4NodeKind::Symlink
            );
            assert_eq!(fs.resolve_path("/work/sym.bin", true).unwrap().ino, f.ino);

            // 符号链接环检测
            fs.create_symlink(dir.ino, "loop_a", "/work/loop_b")
                .unwrap();
            fs.create_symlink(dir.ino, "loop_b", "/work/loop_a")
                .unwrap();
            assert_eq!(
                fs.resolve_path("/work/loop_a", true),
                Err(FsError::TooManySymlinks)
            );
            let la = fs.unlink(dir.ino, "loop_a").unwrap();
            if la.requires_reap() {
                fs.reap_unlinked(la.ino).unwrap();
            }
            let lb = fs.unlink(dir.ino, "loop_b").unwrap();
            if lb.requires_reap() {
                fs.reap_unlinked(lb.ino).unwrap();
            }

            // 硬链接与延迟回收语义
            fs.hard_link(f.ino, dir.ino, "hard.bin").unwrap();
            let u1 = fs.unlink(dir.ino, "data.bin").unwrap();
            assert!(!u1.requires_reap());
            assert_eq!(
                fs.read_file_all("/work/hard.bin").unwrap(),
                &payload[..5000]
            );

            // 跨目录重命名与非空目录删除拒绝
            let dst_dir = fs.create_dir(root, "archive", 0o755).unwrap();
            fs.rename(dir.ino, "hard.bin", dst_dir.ino, "final.bin")
                .unwrap();
            assert_eq!(fs.rmdir(root, "archive"), Err(FsError::NotEmpty));

            // 删除空目录
            let tmp_dir = fs.create_dir(root, "empty_dir", 0o755).unwrap();
            let rd = fs.rmdir(root, "empty_dir").unwrap();
            if rd.requires_reap() {
                fs.reap_unlinked(rd.ino).unwrap();
            }
            assert_eq!(fs.lookup(root, "empty_dir").unwrap(), None);
            let _ = tmp_dir;

            assert!(fs.sectors_read() > 0);
            assert!(fs.sectors_written() > 0);
            fs.sync().unwrap();
            fs.unmount().unwrap();
        }

        // 2. 重挂载校验持久化内容与目录结构
        {
            let disk = MemoryDisk::new(&mut backing).unwrap();
            let mut fs = Ext4Fs::mount(disk).unwrap();
            let archive_ino = fs.resolve_path("/archive", true).unwrap().ino;
            let entries = fs.read_dir(archive_ino).unwrap();
            assert!(entries.iter().any(|e| e.name == "final.bin"));
            let data = fs.read_file_all("/archive/final.bin").unwrap();
            assert_eq!(data.len(), 5000);
            for (i, &b) in data.iter().enumerate() {
                assert_eq!(b, ((i * 13 + 7) & 0xff) as u8);
            }
            let sym_ino = fs.resolve_path("/work/sym.bin", false).unwrap().ino;
            assert_eq!(fs.read_symlink(sym_ino).unwrap(), "/work/data.bin");
            fs.unmount().unwrap();
        }

        // 3. 只读挂载拒绝任何写操作
        {
            let disk = MemoryDisk::new(&mut backing).unwrap();
            let mut fs = Ext4Fs::mount_readonly(disk).unwrap();
            assert!(fs.is_read_only());
            let root = fs.root_inode();
            assert_eq!(
                fs.create_file(root, "ro.txt", 0o644),
                Err(FsError::ReadOnly)
            );
            assert_eq!(fs.read_file_all("/archive/final.bin").unwrap().len(), 5000);
            fs.unmount().unwrap();
        }
    }

    #[test]
    fn ext4_propagates_io_and_corrupt_errors() {
        let mut bad = OwnedDisk::new(4 * 1024 * 1024);
        bad.fail_io = true;
        assert_eq!(Ext4Fs::mount(bad).err(), Some(FsError::Io));

        let blank = OwnedDisk::new(4 * 1024 * 1024);
        assert_eq!(Ext4Fs::mount(blank).err(), Some(FsError::Corrupted));
    }

    #[test]
    fn ext4_set_owner_and_init_owner() {
        use core::sync::atomic::{AtomicI64, Ordering as AtomicOrdering};
        static NOW_SEC: AtomicI64 = AtomicI64::new(1_700_000_100);
        NOW_SEC.store(1_700_000_100, AtomicOrdering::SeqCst);
        let clock = FsClock::new(|| (NOW_SEC.load(AtomicOrdering::SeqCst), 0));

        let mut backing = vec![0u8; 32 * 1024 * 1024];
        let ino;
        let init_ino;
        {
            let disk = MemoryDisk::new(&mut backing).unwrap();
            let disk = Ext4Fs::format(disk).unwrap();
            let mut fs = Ext4Fs::mount_with_clock(disk, clock, false).unwrap();
            let root = fs.root_inode();

            let f = fs.create_file(root, "plain", 0o0644).unwrap();
            ino = f.ino;
            let suid = fs.create_file(root, "suid", 0o4644).unwrap();
            let setid = fs.create_file(root, "setid", 0o6755).unwrap();
            let ctime0 = fs.stat(ino).unwrap().ctime;
            NOW_SEC.store(1_700_000_200, AtomicOrdering::SeqCst);
            for (ino, expected_mode, expected_ctime) in [
                (ino, 0o0644, ctime0),
                (suid.ino, 0o0644, 1_700_000_200),
                (setid.ino, 0o0755, 1_700_000_200),
            ] {
                fs.set_owner(ino, None, None).unwrap();
                let stat = fs.stat(ino).unwrap();
                assert_eq!(
                    (stat.mode & 0o7777, stat.uid, stat.gid, stat.ctime),
                    (expected_mode, 0, 0, expected_ctime),
                );
            }

            fs.set_owner(ino, Some(1000), Some(1001)).unwrap();
            let st1 = fs.stat(ino).unwrap();
            assert_eq!((st1.mode & 0o7777, st1.uid, st1.gid), (0o0644, 1000, 1001));
            assert!(st1.ctime >= 1_700_000_200);

            // root 修改属主时，按组执行位决定是否清除 S_ISGID。
            fs.set_mode(ino, 0o2644).unwrap();
            fs.set_owner(ino, Some(1000), Some(1002)).unwrap();
            assert_eq!(fs.stat(ino).unwrap().mode & 0o7777, 0o2644);
            fs.set_mode(ino, 0o2654).unwrap();
            fs.set_owner(ino, Some(1000), Some(1003)).unwrap();
            assert_eq!(fs.stat(ino).unwrap().mode & 0o7777, 0o0654);

            // init_owner 初始化新建文件属主时保留特权位。
            let f2 = fs.create_file(root, "created_suid", 0o4755).unwrap();
            init_ino = f2.ino;
            fs.init_owner(init_ino, 2000, 2001).unwrap();
            let st2 = fs.stat(init_ino).unwrap();
            assert_eq!((st2.mode & 0o7777, st2.uid, st2.gid), (0o4755, 2000, 2001));

            fs.sync().unwrap();
            fs.unmount().unwrap();
        }

        // 只读重挂载校验落盘持久化与只读拒绝。
        {
            let disk = MemoryDisk::new(&mut backing).unwrap();
            let mut fs = Ext4Fs::mount_readonly(disk).unwrap();
            let st1 = fs.stat(ino).unwrap();
            assert_eq!((st1.mode & 0o7777, st1.uid, st1.gid), (0o0654, 1000, 1003));
            let st2 = fs.stat(init_ino).unwrap();
            assert_eq!((st2.mode & 0o7777, st2.uid, st2.gid), (0o4755, 2000, 2001));
            assert_eq!(fs.set_owner(ino, Some(0), Some(0)), Err(FsError::ReadOnly));
            assert_eq!(fs.init_owner(ino, 0, 0), Err(FsError::ReadOnly));
            fs.unmount().unwrap();
        }
    }
}
