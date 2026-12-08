//! 将 `Fat32Fs<D>` 适配为统一 VFS `Filesystem` 后端。

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

use crate::block::BlockDevice;
use crate::fs::error::FsError;
use crate::fs::fat32::{Fat32Fs, Fat32Stat};
use crate::fs::vfs::{DirEntry, FileTime, Filesystem, FsCreds, FsStats, Metadata, NodeKind};

static NEXT_FAT_DEV_ID: AtomicU64 = AtomicU64::new(100);

/// 线程安全封装的可读写/只读 FAT32 VFS 后端。
pub struct Fat32Filesystem<D: BlockDevice + Send + 'static> {
    dev_id: u64,
    dir_mask: u16,
    inner: Mutex<Fat32Fs<D>>,
}

impl<D: BlockDevice + Send + 'static> Fat32Filesystem<D> {
    pub fn new(fs: Fat32Fs<D>) -> Self {
        Self::with_dir_mask(fs, 0o022)
    }

    pub(crate) fn with_dir_mask(fs: Fat32Fs<D>, dir_mask: u16) -> Self {
        Self {
            dev_id: NEXT_FAT_DEV_ID.fetch_add(1, Ordering::Relaxed),
            dir_mask,
            inner: Mutex::new(fs),
        }
    }

    fn map_stat(&self, st: Fat32Stat) -> Metadata {
        let mode = if st.kind == NodeKind::Directory {
            (st.mode & !0o777) | (0o777 & !self.dir_mask)
        } else {
            st.mode
        };
        Metadata {
            dev: self.dev_id,
            ino: st.ino,
            kind: st.kind,
            mode,
            rdev: 0,
            uid: 0,
            gid: 0,
            nlink: st.nlink,
            size: st.size,
            blocks: st.blocks,
            atime: i64::from(st.atime),
            mtime: i64::from(st.mtime),
            ctime: i64::from(st.ctime),
        }
    }
}

impl<D: BlockDevice + Send + 'static> Filesystem for Fat32Filesystem<D> {
    fn io_sectors(&self) -> (u64, u64) {
        let fs = self.inner.lock();
        (fs.sectors_read(), fs.sectors_written())
    }

    fn name(&self) -> &'static str {
        "vfat"
    }

    fn is_read_only(&self) -> bool {
        self.inner.lock().is_read_only()
    }

    fn stats(&self) -> Result<FsStats, FsError> {
        Ok(self.inner.lock().stats(self.dev_id))
    }

    fn set_times(&self, ino: u64, times: [FileTime; 2]) -> Result<(), FsError> {
        self.inner.lock().set_times(ino, times)
    }

    fn set_owner_as(
        &self,
        ino: u64,
        uid: Option<u32>,
        gid: Option<u32>,
        _creds: &FsCreds,
    ) -> Result<(), FsError> {
        let fs = self.inner.lock();
        if fs.is_read_only() {
            return Err(FsError::ReadOnly);
        }
        fs.stat(ino)?;
        // FAT32 的属主是挂载默认值，目录项没有 UID/GID 字段。
        if uid.is_none_or(|u| u == 0) && gid.is_none_or(|g| g == 0) {
            Ok(())
        } else {
            Err(FsError::NotPermitted)
        }
    }

    fn init_owner(&self, ino: u64, _uid: u32, _gid: u32) -> Result<(), FsError> {
        let fs = self.inner.lock();
        if fs.is_read_only() {
            return Err(FsError::ReadOnly);
        }
        fs.stat(ino)?;
        Ok(())
    }

    fn root_inode(&self) -> u64 {
        self.inner.lock().root_inode()
    }

    fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
        let st = self.inner.lock().stat(ino)?;
        Ok(self.map_stat(st))
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        let found = self.inner.lock().lookup(parent, name)?;
        Ok(found.map(|st| self.map_stat(st)))
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        let entries = self.inner.lock().read_dir(dir_ino)?;
        Ok(entries
            .into_iter()
            .map(|e| DirEntry {
                ino: e.ino,
                kind: e.kind,
                name: e.name,
            })
            .collect())
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        self.inner.lock().read_at(ino, offset, buf)
    }

    fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        self.inner.lock().write_at(ino, offset, data)
    }

    fn append_at(&self, ino: u64, data: &[u8]) -> Result<(u64, usize), FsError> {
        let mut fs = self.inner.lock();
        let end = fs.stat(ino)?.size;
        let n = fs.write_at(ino, end, data)?;
        Ok((end.saturating_add(n as u64), n))
    }

    fn truncate(&self, ino: u64, size: u64) -> Result<(), FsError> {
        self.inner.lock().truncate(ino, size)
    }

    fn create_file(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
        let st = self.inner.lock().create_file(parent, name, mode)?;
        Ok(self.map_stat(st))
    }

    fn create_dir(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
        let st = self.inner.lock().create_dir(parent, name, mode)?;
        Ok(self.map_stat(st))
    }

    fn create_symlink(
        &self,
        _parent: u64,
        _name: &str,
        _target: &str,
    ) -> Result<Metadata, FsError> {
        Err(FsError::Unsupported)
    }

    fn read_symlink(&self, _ino: u64) -> Result<String, FsError> {
        Err(FsError::InvalidInput)
    }

    fn hard_link(&self, _target: u64, _parent: u64, _name: &str) -> Result<Metadata, FsError> {
        Err(FsError::Unsupported)
    }

    fn unlink(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        self.inner.lock().unlink(parent, name)
    }

    fn rmdir(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        self.inner.lock().rmdir(parent, name)
    }

    fn reap_unlinked(&self, ino: u64) -> Result<(), FsError> {
        self.inner.lock().reap_unlinked(ino)
    }

    fn rename(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> Result<Option<(u64, bool)>, FsError> {
        self.inner
            .lock()
            .rename(old_parent, old_name, new_parent, new_name)
    }

    fn sync(&self) -> Result<(), FsError> {
        self.inner.lock().sync()
    }

    fn unmount(&self) -> Result<(), FsError> {
        self.inner.lock().unmount()
    }
}
