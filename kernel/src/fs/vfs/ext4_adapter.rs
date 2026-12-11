//! 将 `Ext4Fs<D>` 适配为统一 VFS `Filesystem` 后端。

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

use crate::block::BlockDevice;
use crate::fs::error::FsError;
use crate::fs::ext4::{Ext4Fs, Ext4NodeKind, Ext4Stat};
use crate::fs::vfs::{DirEntry, Filesystem, FsCreds, Metadata, NodeKind};

/// 为每个独立挂载的 Ext4 实例分配唯一设备号（避开 DevFs=2 / ProcFs=3）。
static NEXT_EXT4_DEV_ID: AtomicU64 = AtomicU64::new(10);

/// 线程安全封装的可读写/只读 Ext4 VFS 后端。
pub struct Ext4Filesystem<D: BlockDevice + Send + 'static> {
    dev_id: u64,
    inner: Mutex<Ext4Fs<D>>,
}

impl<D: BlockDevice + Send + 'static> Ext4Filesystem<D> {
    pub fn new(fs: Ext4Fs<D>) -> Self {
        Self {
            dev_id: NEXT_EXT4_DEV_ID.fetch_add(1, Ordering::Relaxed),
            inner: Mutex::new(fs),
        }
    }

    pub fn unmount(&self) -> Result<(), FsError> {
        self.inner.lock().unmount()
    }
}

fn map_kind(kind: Ext4NodeKind) -> NodeKind {
    match kind {
        Ext4NodeKind::RegularFile => NodeKind::RegularFile,
        Ext4NodeKind::Directory => NodeKind::Directory,
        Ext4NodeKind::Symlink => NodeKind::Symlink,
        Ext4NodeKind::CharDevice => NodeKind::CharDevice,
        Ext4NodeKind::BlockDevice => NodeKind::BlockDevice,
        Ext4NodeKind::Fifo => NodeKind::Fifo,
        Ext4NodeKind::Socket => NodeKind::Socket,
        Ext4NodeKind::Unknown => NodeKind::RegularFile,
    }
}

fn map_stat(dev_id: u64, st: Ext4Stat) -> Metadata {
    Metadata {
        dev: dev_id,
        ino: u64::from(st.ino),
        kind: map_kind(st.kind),
        mode: st.mode,
        rdev: 0,
        uid: st.uid,
        gid: st.gid,
        nlink: st.nlink,
        size: st.size,
        blocks: st.blocks,
        atime: i64::from(st.atime),
        mtime: i64::from(st.mtime),
        ctime: i64::from(st.ctime),
    }
}

fn ino_u32(ino: u64) -> Result<u32, FsError> {
    u32::try_from(ino).map_err(|_| FsError::InvalidInput)
}

impl<D: BlockDevice + Send + 'static> Filesystem for Ext4Filesystem<D> {
    fn io_sectors(&self) -> (u64, u64) {
        let fs = self.inner.lock();
        (fs.sectors_read(), fs.sectors_written())
    }

    fn stats(&self) -> Result<super::FsStats, FsError> {
        Ok(self.inner.lock().stats(self.dev_id))
    }

    fn set_times(&self, ino: u64, times: [super::FileTime; 2]) -> Result<(), FsError> {
        self.inner.lock().set_times(ino_u32(ino)?, times)
    }

    fn set_mode(&self, ino: u64, mode: u16) -> Result<(), FsError> {
        self.inner.lock().set_mode(ino_u32(ino)?, mode)
    }

    fn set_owner_as(
        &self,
        ino: u64,
        uid: Option<u32>,
        gid: Option<u32>,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        self.inner
            .lock()
            .set_owner_as(ino_u32(ino)?, uid, gid, creds)
    }

    fn init_owner(&self, ino: u64, uid: u32, gid: u32) -> Result<(), FsError> {
        self.inner.lock().init_owner(ino_u32(ino)?, uid, gid)
    }

    fn name(&self) -> &'static str {
        "ext4"
    }

    fn is_read_only(&self) -> bool {
        self.inner.lock().is_read_only()
    }

    fn root_inode(&self) -> u64 {
        u64::from(self.inner.lock().root_inode())
    }

    fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
        let st = self.inner.lock().stat(ino_u32(ino)?)?;
        Ok(map_stat(self.dev_id, st))
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        let found = self.inner.lock().lookup(ino_u32(parent)?, name)?;
        Ok(found.map(|st| map_stat(self.dev_id, st)))
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        let entries = self.inner.lock().read_dir(ino_u32(dir_ino)?)?;
        Ok(entries
            .into_iter()
            .map(|e| DirEntry {
                ino: u64::from(e.ino),
                kind: map_kind(e.kind),
                name: e.name,
            })
            .collect())
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        self.inner.lock().read_at(ino_u32(ino)?, offset, buf)
    }

    fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        self.inner.lock().write_at(ino_u32(ino)?, offset, data)
    }

    fn append_at(&self, ino: u64, data: &[u8]) -> Result<(u64, usize), FsError> {
        let ino = ino_u32(ino)?;
        let mut fs = self.inner.lock();
        let end = fs.stat(ino)?.size;
        let n = fs.write_at(ino, end, data)?;
        Ok((end.saturating_add(n as u64), n))
    }

    fn truncate(&self, ino: u64, size: u64) -> Result<(), FsError> {
        self.inner.lock().truncate(ino_u32(ino)?, size)
    }

    fn fallocate(&self, ino: u64, mode: u32, offset: u64, len: u64) -> Result<(), FsError> {
        self.inner
            .lock()
            .fallocate(ino_u32(ino)?, mode, offset, len)
    }

    fn create_file(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
        let st = self
            .inner
            .lock()
            .create_file(ino_u32(parent)?, name, mode)?;
        Ok(map_stat(self.dev_id, st))
    }

    fn create_special(
        &self,
        parent: u64,
        name: &str,
        kind: NodeKind,
        mode: u16,
    ) -> Result<Metadata, FsError> {
        let ext4_kind = match kind {
            NodeKind::Fifo => Ext4NodeKind::Fifo,
            NodeKind::Socket => Ext4NodeKind::Socket,
            NodeKind::CharDevice => Ext4NodeKind::CharDevice,
            NodeKind::BlockDevice => Ext4NodeKind::BlockDevice,
            _ => return Err(FsError::InvalidInput),
        };
        let st = self
            .inner
            .lock()
            .create_special(ino_u32(parent)?, name, ext4_kind, mode)?;
        Ok(map_stat(self.dev_id, st))
    }

    fn create_dir(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
        let st = self.inner.lock().create_dir(ino_u32(parent)?, name, mode)?;
        Ok(map_stat(self.dev_id, st))
    }

    fn create_symlink(&self, parent: u64, name: &str, target: &str) -> Result<Metadata, FsError> {
        let st = self
            .inner
            .lock()
            .create_symlink(ino_u32(parent)?, name, target)?;
        Ok(map_stat(self.dev_id, st))
    }

    fn read_symlink(&self, ino: u64) -> Result<String, FsError> {
        self.inner.lock().read_symlink(ino_u32(ino)?)
    }

    fn hard_link(&self, target: u64, parent: u64, name: &str) -> Result<Metadata, FsError> {
        let st = self
            .inner
            .lock()
            .hard_link(ino_u32(target)?, ino_u32(parent)?, name)?;
        Ok(map_stat(self.dev_id, st))
    }

    fn unlink(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        let outcome = self.inner.lock().unlink(ino_u32(parent)?, name)?;
        Ok((u64::from(outcome.ino), outcome.requires_reap()))
    }

    fn rmdir(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        let outcome = self.inner.lock().rmdir(ino_u32(parent)?, name)?;
        Ok((u64::from(outcome.ino), outcome.requires_reap()))
    }

    fn reap_unlinked(&self, ino: u64) -> Result<(), FsError> {
        self.inner.lock().reap_unlinked(ino_u32(ino)?)
    }

    fn rename(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> Result<Option<(u64, bool)>, FsError> {
        let replaced = self.inner.lock().rename(
            ino_u32(old_parent)?,
            old_name,
            ino_u32(new_parent)?,
            new_name,
        )?;
        Ok(replaced.map(|o| (u64::from(o.ino), o.requires_reap())))
    }

    fn sync(&self) -> Result<(), FsError> {
        self.inner.lock().sync()
    }

    fn unmount(&self) -> Result<(), FsError> {
        self.inner.lock().unmount()
    }
}
