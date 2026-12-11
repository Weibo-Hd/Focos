//! 架构无关、无 unsafe 的稀疏内存临时文件系统（用于 `/tmp` 与 `/dev/shm`）。

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use spin::Mutex;

use crate::fs::error::FsError;
use crate::fs::ext4::FsClock;
use crate::fs::vfs::{DirEntry, FileTime, Filesystem, FsCreds, FsStats, Metadata, NodeKind};

const PAGE_BYTES: usize = 4096;
const ROOT_INO: u64 = 1;
const TMPFS_MAGIC: u64 = 0x0102_1994;
/// 每个 TmpFs 实例受控的页数上限（8 MiB），避免大临时文件耗尽 32 MiB 内核全局堆。
const MAX_PAGES: usize = 2048;
/// 每个 TmpFs 实例受控的 inode 数量上限，与 `stats()` 一致。
const MAX_INODES: usize = 4096;

enum TmpData {
    File {
        size: u64,
        pages: BTreeMap<u64, Box<[u8; PAGE_BYTES]>>,
    },
    Dir {
        parent: u64,
        entries: BTreeMap<String, u64>,
    },
    Symlink(String),
    Special(NodeKind),
}

struct TmpNode {
    ino: u64,
    mode: u16,
    uid: u32,
    gid: u32,
    nlink: u16,
    atime: i64,
    mtime: i64,
    ctime: i64,
    data: TmpData,
}

impl TmpNode {
    fn kind(&self) -> NodeKind {
        match self.data {
            TmpData::File { .. } => NodeKind::RegularFile,
            TmpData::Dir { .. } => NodeKind::Directory,
            TmpData::Symlink(_) => NodeKind::Symlink,
            TmpData::Special(kind) => kind,
        }
    }

    fn size(&self) -> u64 {
        match &self.data {
            TmpData::File { size, .. } => *size,
            TmpData::Dir { .. } | TmpData::Special(_) => 0,
            TmpData::Symlink(target) => target.len() as u64,
        }
    }

    fn blocks(&self) -> u64 {
        match &self.data {
            TmpData::File { pages, .. } => (pages.len() as u64) * ((PAGE_BYTES / 512) as u64),
            _ => 0,
        }
    }

    fn metadata(&self, dev: u64) -> Metadata {
        Metadata {
            dev,
            ino: self.ino,
            kind: self.kind(),
            mode: self.mode,
            rdev: 0,
            uid: self.uid,
            gid: self.gid,
            nlink: self.nlink,
            size: self.size(),
            blocks: self.blocks(),
            atime: self.atime,
            mtime: self.mtime,
            ctime: self.ctime,
        }
    }
}

struct TmpInner {
    dev: u64,
    clock: FsClock,
    next_ino: u64,
    used_pages: usize,
    nodes: BTreeMap<u64, TmpNode>,
}

impl TmpInner {
    fn now_sec(&self) -> i64 {
        self.clock.now_sec_ns().0
    }

    fn node(&self, ino: u64) -> Result<&TmpNode, FsError> {
        self.nodes.get(&ino).ok_or(FsError::NotFound)
    }

    fn node_mut(&mut self, ino: u64) -> Result<&mut TmpNode, FsError> {
        self.nodes.get_mut(&ino).ok_or(FsError::NotFound)
    }

    fn write_at_locked(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        if data.is_empty() {
            let n = self.node(ino)?;
            if n.kind() == NodeKind::Directory {
                return Err(FsError::IsADirectory);
            }
            return Ok(0);
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(FsError::FileTooLarge)?;
        if end > i64::MAX as u64 {
            return Err(FsError::FileTooLarge);
        }
        let now = self.now_sec();
        // 第一阶段：只读扫描缺失的非零页并校验配额，全部预分配成功后再提交，避免部分写入污染。
        let mut missing = Vec::new();
        {
            let node = self.node(ino)?;
            let TmpData::File { pages, .. } = &node.data else {
                return Err(match node.kind() {
                    NodeKind::Directory => FsError::IsADirectory,
                    _ => FsError::InvalidInput,
                });
            };
            let mut scan = 0usize;
            while scan < data.len() {
                let pos = offset + scan as u64;
                let page_idx = pos / PAGE_BYTES as u64;
                let page_off = (pos % PAGE_BYTES as u64) as usize;
                let take = (PAGE_BYTES - page_off).min(data.len() - scan);
                let chunk = &data[scan..scan + take];
                if !pages.contains_key(&page_idx) && chunk.iter().any(|&b| b != 0) {
                    missing.try_reserve(1).map_err(|_| FsError::NoSpace)?;
                    missing.push(page_idx);
                }
                scan += take;
            }
        }
        if self
            .used_pages
            .checked_add(missing.len())
            .is_none_or(|n| n > MAX_PAGES)
        {
            return Err(FsError::NoSpace);
        }
        let mut staged: Vec<(u64, Box<[u8; PAGE_BYTES]>)> = Vec::new();
        staged
            .try_reserve_exact(missing.len())
            .map_err(|_| FsError::NoSpace)?;
        for page_idx in missing {
            let mut raw = Vec::new();
            raw.try_reserve_exact(PAGE_BYTES)
                .map_err(|_| FsError::NoSpace)?;
            raw.resize(PAGE_BYTES, 0);
            let boxed: Box<[u8; PAGE_BYTES]> = raw
                .into_boxed_slice()
                .try_into()
                .map_err(|_| FsError::NoSpace)?;
            staged.push((page_idx, boxed));
        }
        // 第二阶段：提交新页与数据，此阶段不再可能因空间不足失败。
        let added = staged.len();
        let node = self.node_mut(ino)?;
        let TmpData::File { size, pages } = &mut node.data else {
            return Err(FsError::InvalidInput);
        };
        for (page_idx, boxed) in staged {
            pages.insert(page_idx, boxed);
        }
        let mut done = 0usize;
        while done < data.len() {
            let pos = offset + done as u64;
            let page_idx = pos / PAGE_BYTES as u64;
            let page_off = (pos % PAGE_BYTES as u64) as usize;
            let take = (PAGE_BYTES - page_off).min(data.len() - done);
            if let Some(page) = pages.get_mut(&page_idx) {
                page[page_off..page_off + take].copy_from_slice(&data[done..done + take]);
            }
            done += take;
        }
        if end > *size {
            *size = end;
        }
        node.mtime = now;
        node.ctime = now;
        self.used_pages += added;
        Ok(done)
    }
}

/// 稀疏内存临时文件系统。
pub struct TmpFs {
    read_only: bool,
    inner: Mutex<TmpInner>,
}

impl TmpFs {
    pub fn with_clock(dev: u64, clock: FsClock) -> Self {
        Self::with_clock_ro(dev, clock, false)
    }

    pub fn with_clock_ro(dev: u64, clock: FsClock, read_only: bool) -> Self {
        let now = clock.now_sec_ns().0;
        let mut nodes = BTreeMap::new();
        nodes.insert(
            ROOT_INO,
            TmpNode {
                ino: ROOT_INO,
                mode: 0o041777,
                uid: 0,
                gid: 0,
                nlink: 2,
                atime: now,
                mtime: now,
                ctime: now,
                data: TmpData::Dir {
                    parent: ROOT_INO,
                    entries: BTreeMap::new(),
                },
            },
        );
        Self {
            read_only,
            inner: Mutex::new(TmpInner {
                dev,
                clock,
                next_ino: ROOT_INO + 1,
                used_pages: 0,
                nodes,
            }),
        }
    }
}

fn validate_name(name: &str) -> Result<(), FsError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(FsError::InvalidInput);
    }
    if name.len() > 255 {
        return Err(FsError::NameTooLong);
    }
    Ok(())
}

impl Filesystem for TmpFs {
    fn name(&self) -> &'static str {
        "tmpfs"
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn stats(&self) -> Result<FsStats, FsError> {
        let inner = self.inner.lock();
        let total_blocks = MAX_PAGES as u64;
        let free = total_blocks.saturating_sub(inner.used_pages as u64);
        Ok(FsStats {
            magic: TMPFS_MAGIC,
            block_size: PAGE_BYTES as u64,
            blocks: total_blocks,
            free,
            available: free,
            inodes: MAX_INODES as u64,
            free_inodes: (MAX_INODES as u64).saturating_sub(inner.nodes.len() as u64),
            id: inner.dev,
            read_only: self.read_only,
            nosuid: false,
        })
    }

    fn set_times(&self, ino: u64, times: [FileTime; 2]) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        let now = inner.now_sec();
        let node = inner.node_mut(ino)?;
        match times[0] {
            FileTime::Omit => {}
            FileTime::Now => node.atime = now,
            FileTime::Set(s) => node.atime = s,
        }
        match times[1] {
            FileTime::Omit => {}
            FileTime::Now => node.mtime = now,
            FileTime::Set(s) => node.mtime = s,
        }
        node.ctime = now;
        Ok(())
    }

    fn set_mode(&self, ino: u64, mode: u16) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        let now = inner.now_sec();
        let node = inner.node_mut(ino)?;
        node.mode = (node.mode & !0o7777) | (mode & 0o7777);
        node.ctime = now;
        Ok(())
    }

    fn set_owner_as(
        &self,
        ino: u64,
        uid: Option<u32>,
        gid: Option<u32>,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        let now = inner.now_sec();
        let node = inner.node_mut(ino)?;
        let mode = if node.kind() == NodeKind::RegularFile {
            creds.mode_without_setid(node.mode, node.gid)
        } else {
            node.mode
        };
        if uid.is_none() && gid.is_none() && mode == node.mode {
            return Ok(());
        }
        if let Some(u) = uid {
            node.uid = u;
        }
        if let Some(g) = gid {
            node.gid = g;
        }
        node.mode = mode;
        node.ctime = now;
        Ok(())
    }

    fn init_owner(&self, ino: u64, uid: u32, gid: u32) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        let node = inner.node_mut(ino)?;
        node.uid = uid;
        node.gid = gid;
        Ok(())
    }

    fn root_inode(&self) -> u64 {
        ROOT_INO
    }

    fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
        let inner = self.inner.lock();
        Ok(inner.node(ino)?.metadata(inner.dev))
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        let inner = self.inner.lock();
        let dir = inner.node(parent)?;
        let TmpData::Dir {
            parent: up,
            entries,
        } = &dir.data
        else {
            return Err(FsError::NotADirectory);
        };
        let target_ino = match name {
            "." => Some(parent),
            ".." => Some(*up),
            _ => entries.get(name).copied(),
        };
        match target_ino {
            Some(ino) => Ok(Some(inner.node(ino)?.metadata(inner.dev))),
            None => Ok(None),
        }
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        let inner = self.inner.lock();
        let dir = inner.node(dir_ino)?;
        let TmpData::Dir { parent, entries } = &dir.data else {
            return Err(FsError::NotADirectory);
        };
        let mut out = Vec::with_capacity(entries.len() + 2);
        out.push(DirEntry {
            ino: dir_ino,
            kind: NodeKind::Directory,
            name: ".".to_string(),
        });
        out.push(DirEntry {
            ino: *parent,
            kind: NodeKind::Directory,
            name: "..".to_string(),
        });
        for (name, &ino) in entries {
            if let Some(node) = inner.nodes.get(&ino) {
                out.push(DirEntry {
                    ino,
                    kind: node.kind(),
                    name: name.clone(),
                });
            }
        }
        Ok(out)
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        let inner = self.inner.lock();
        let node = inner.node(ino)?;
        let TmpData::File { size, pages } = &node.data else {
            return Err(match node.kind() {
                NodeKind::Directory => FsError::IsADirectory,
                _ => FsError::InvalidInput,
            });
        };
        if buf.is_empty() || offset >= *size {
            return Ok(0);
        }
        let to_read = (*size - offset).min(buf.len() as u64) as usize;
        let mut done = 0usize;
        while done < to_read {
            let pos = offset + done as u64;
            let page_idx = pos / PAGE_BYTES as u64;
            let page_off = (pos % PAGE_BYTES as u64) as usize;
            let take = (PAGE_BYTES - page_off).min(to_read - done);
            if let Some(page) = pages.get(&page_idx) {
                buf[done..done + take].copy_from_slice(&page[page_off..page_off + take]);
            } else {
                buf[done..done + take].fill(0);
            }
            done += take;
        }
        Ok(to_read)
    }

    fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        self.inner.lock().write_at_locked(ino, offset, data)
    }

    fn append_at(&self, ino: u64, data: &[u8]) -> Result<(u64, usize), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let mut inner = self.inner.lock();
        let end = inner.node(ino)?.size();
        let n = inner.write_at_locked(ino, end, data)?;
        Ok((end.saturating_add(n as u64), n))
    }

    fn truncate(&self, ino: u64, new_size: u64) -> Result<(), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        if new_size > i64::MAX as u64 {
            return Err(FsError::FileTooLarge);
        }
        let mut inner = self.inner.lock();
        let now = inner.now_sec();
        let node = inner.node_mut(ino)?;
        let TmpData::File { size, pages } = &mut node.data else {
            return Err(match node.kind() {
                NodeKind::Directory => FsError::IsADirectory,
                _ => FsError::InvalidInput,
            });
        };
        let mut freed = 0usize;
        if new_size < *size {
            let keep_pages = new_size.div_ceil(PAGE_BYTES as u64);
            let before = pages.len();
            pages.retain(|&idx, _| idx < keep_pages);
            freed = before - pages.len();
            let rem = (new_size % PAGE_BYTES as u64) as usize;
            if rem != 0
                && let Some(tail) = pages.get_mut(&(new_size / PAGE_BYTES as u64))
            {
                tail[rem..].fill(0);
            }
        }
        *size = new_size;
        node.mtime = now;
        node.ctime = now;
        inner.used_pages = inner.used_pages.saturating_sub(freed);
        Ok(())
    }

    fn fallocate(&self, ino: u64, mode: u32, offset: u64, len: u64) -> Result<(), FsError> {
        const FALLOC_FL_KEEP_SIZE: u32 = 1;
        const FALLOC_FL_PUNCH_HOLE: u32 = 2;
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let end = offset.checked_add(len).ok_or(FsError::FileTooLarge)?;
        if end > i64::MAX as u64 {
            return Err(FsError::FileTooLarge);
        }
        let mut inner = self.inner.lock();
        let now = inner.now_sec();
        match mode {
            0 => {
                // 两阶段预分配缺失页并校验配额，确保 st_blocks 真实增长且失败无部分污染。
                let first_page = offset / PAGE_BYTES as u64;
                let last_page = end.div_ceil(PAGE_BYTES as u64);
                let mut missing = Vec::new();
                {
                    let node = inner.node(ino)?;
                    let TmpData::File { pages, .. } = &node.data else {
                        return Err(match node.kind() {
                            NodeKind::Directory => FsError::IsADirectory,
                            _ => FsError::InvalidInput,
                        });
                    };
                    for page_idx in first_page..last_page {
                        if !pages.contains_key(&page_idx) {
                            missing.try_reserve(1).map_err(|_| FsError::NoSpace)?;
                            missing.push(page_idx);
                        }
                    }
                }
                if inner
                    .used_pages
                    .checked_add(missing.len())
                    .is_none_or(|n| n > MAX_PAGES)
                {
                    return Err(FsError::NoSpace);
                }
                let mut staged: Vec<(u64, Box<[u8; PAGE_BYTES]>)> = Vec::new();
                staged
                    .try_reserve_exact(missing.len())
                    .map_err(|_| FsError::NoSpace)?;
                for page_idx in missing {
                    let mut raw = Vec::new();
                    raw.try_reserve_exact(PAGE_BYTES)
                        .map_err(|_| FsError::NoSpace)?;
                    raw.resize(PAGE_BYTES, 0);
                    let boxed: Box<[u8; PAGE_BYTES]> = raw
                        .into_boxed_slice()
                        .try_into()
                        .map_err(|_| FsError::NoSpace)?;
                    staged.push((page_idx, boxed));
                }
                let added = staged.len();
                let node = inner.node_mut(ino)?;
                if let TmpData::File { size, pages } = &mut node.data {
                    for (page_idx, buf) in staged {
                        pages.insert(page_idx, buf);
                    }
                    if end > *size {
                        *size = end;
                    }
                }
                node.mtime = now;
                node.ctime = now;
                inner.used_pages += added;
                Ok(())
            }
            m if m == (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE) => {
                let mut freed = 0usize;
                let node = inner.node_mut(ino)?;
                let TmpData::File { size, pages } = &mut node.data else {
                    return Err(match node.kind() {
                        NodeKind::Directory => FsError::IsADirectory,
                        _ => FsError::InvalidInput,
                    });
                };
                let hole_end = end.min(*size);
                if offset < hole_end {
                    let first_page = offset / PAGE_BYTES as u64;
                    let last_page = (hole_end - 1) / PAGE_BYTES as u64;
                    let start_in = (offset % PAGE_BYTES as u64) as usize;
                    let end_in = ((hole_end - 1) % PAGE_BYTES as u64) as usize + 1;
                    if first_page == last_page {
                        if start_in == 0 && end_in == PAGE_BYTES {
                            if pages.remove(&first_page).is_some() {
                                freed += 1;
                            }
                        } else if let Some(page) = pages.get_mut(&first_page) {
                            page[start_in..end_in].fill(0);
                        }
                    } else {
                        if start_in == 0 {
                            if pages.remove(&first_page).is_some() {
                                freed += 1;
                            }
                        } else if let Some(page) = pages.get_mut(&first_page) {
                            page[start_in..].fill(0);
                        }
                        if end_in == PAGE_BYTES {
                            if pages.remove(&last_page).is_some() {
                                freed += 1;
                            }
                        } else if let Some(page) = pages.get_mut(&last_page) {
                            page[..end_in].fill(0);
                        }
                        let before = pages.len();
                        pages.retain(|&idx, _| idx <= first_page || idx >= last_page);
                        freed += before - pages.len();
                    }
                    node.mtime = now;
                    node.ctime = now;
                }
                inner.used_pages = inner.used_pages.saturating_sub(freed);
                Ok(())
            }
            _ => Err(FsError::Unsupported),
        }
    }

    fn create_file(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        if inner.nodes.len() >= MAX_INODES {
            return Err(FsError::NoSpace);
        }
        let now = inner.now_sec();
        let ino = inner.next_ino;
        {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            if entries.contains_key(name) {
                return Err(FsError::AlreadyExists);
            }
        }
        inner.next_ino += 1;
        let node = TmpNode {
            ino,
            mode: 0o100000 | (mode & 0o7777),
            uid: 0,
            gid: 0,
            nlink: 1,
            atime: now,
            mtime: now,
            ctime: now,
            data: TmpData::File {
                size: 0,
                pages: BTreeMap::new(),
            },
        };
        let meta = node.metadata(inner.dev);
        inner.nodes.insert(ino, node);
        if let TmpData::Dir { entries, .. } = &mut inner.node_mut(parent)?.data {
            entries.insert(name.to_string(), ino);
        }
        let dir = inner.node_mut(parent)?;
        dir.mtime = now;
        dir.ctime = now;
        Ok(meta)
    }

    fn create_special(
        &self,
        parent: u64,
        name: &str,
        kind: NodeKind,
        mode: u16,
    ) -> Result<Metadata, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        let type_bits = match kind {
            NodeKind::Fifo => 0o010000,
            NodeKind::CharDevice => 0o020000,
            NodeKind::BlockDevice => 0o060000,
            NodeKind::Socket => 0o140000,
            _ => return Err(FsError::InvalidInput),
        };
        validate_name(name)?;
        let mut inner = self.inner.lock();
        if inner.nodes.len() >= MAX_INODES {
            return Err(FsError::NoSpace);
        }
        let now = inner.now_sec();
        let ino = inner.next_ino;
        {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            if entries.contains_key(name) {
                return Err(FsError::AlreadyExists);
            }
        }
        inner.next_ino += 1;
        let node = TmpNode {
            ino,
            mode: type_bits | (mode & 0o7777),
            uid: 0,
            gid: 0,
            nlink: 1,
            atime: now,
            mtime: now,
            ctime: now,
            data: TmpData::Special(kind),
        };
        let meta = node.metadata(inner.dev);
        inner.nodes.insert(ino, node);
        if let TmpData::Dir { entries, .. } = &mut inner.node_mut(parent)?.data {
            entries.insert(name.to_string(), ino);
        }
        let dir = inner.node_mut(parent)?;
        dir.mtime = now;
        dir.ctime = now;
        Ok(meta)
    }

    fn create_dir(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        if inner.nodes.len() >= MAX_INODES {
            return Err(FsError::NoSpace);
        }
        let now = inner.now_sec();
        let ino = inner.next_ino;
        {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            if entries.contains_key(name) {
                return Err(FsError::AlreadyExists);
            }
        }
        inner.next_ino += 1;
        let node = TmpNode {
            ino,
            mode: 0o040000 | (mode & 0o7777),
            uid: 0,
            gid: 0,
            nlink: 2,
            atime: now,
            mtime: now,
            ctime: now,
            data: TmpData::Dir {
                parent,
                entries: BTreeMap::new(),
            },
        };
        let meta = node.metadata(inner.dev);
        inner.nodes.insert(ino, node);
        let dir = inner.node_mut(parent)?;
        if let TmpData::Dir { entries, .. } = &mut dir.data {
            entries.insert(name.to_string(), ino);
        }
        dir.nlink = dir.nlink.saturating_add(1);
        dir.mtime = now;
        dir.ctime = now;
        Ok(meta)
    }

    fn create_symlink(&self, parent: u64, name: &str, target: &str) -> Result<Metadata, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        if inner.nodes.len() >= MAX_INODES {
            return Err(FsError::NoSpace);
        }
        let now = inner.now_sec();
        let ino = inner.next_ino;
        {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            if entries.contains_key(name) {
                return Err(FsError::AlreadyExists);
            }
        }
        inner.next_ino += 1;
        let node = TmpNode {
            ino,
            mode: 0o120777,
            uid: 0,
            gid: 0,
            nlink: 1,
            atime: now,
            mtime: now,
            ctime: now,
            data: TmpData::Symlink(target.to_string()),
        };
        let meta = node.metadata(inner.dev);
        inner.nodes.insert(ino, node);
        let dir = inner.node_mut(parent)?;
        if let TmpData::Dir { entries, .. } = &mut dir.data {
            entries.insert(name.to_string(), ino);
        }
        dir.mtime = now;
        dir.ctime = now;
        Ok(meta)
    }

    fn read_symlink(&self, ino: u64) -> Result<String, FsError> {
        let inner = self.inner.lock();
        match &inner.node(ino)?.data {
            TmpData::Symlink(target) => Ok(target.clone()),
            _ => Err(FsError::InvalidInput),
        }
    }

    fn hard_link(&self, target: u64, parent: u64, name: &str) -> Result<Metadata, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        let now = inner.now_sec();
        if inner.node(target)?.kind() == NodeKind::Directory {
            return Err(FsError::PermissionDenied);
        }
        {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            if entries.contains_key(name) {
                return Err(FsError::AlreadyExists);
            }
        }
        {
            let dir = inner.node_mut(parent)?;
            if let TmpData::Dir { entries, .. } = &mut dir.data {
                entries.insert(name.to_string(), target);
            }
            dir.mtime = now;
            dir.ctime = now;
        }
        let dev = inner.dev;
        let node = inner.node_mut(target)?;
        node.nlink = node.nlink.saturating_add(1);
        node.ctime = now;
        Ok(node.metadata(dev))
    }

    fn unlink(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        let now = inner.now_sec();
        let ino = {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            *entries.get(name).ok_or(FsError::NotFound)?
        };
        if inner.node(ino)?.kind() == NodeKind::Directory {
            return Err(FsError::IsADirectory);
        }
        let dir = inner.node_mut(parent)?;
        if let TmpData::Dir { entries, .. } = &mut dir.data {
            entries.remove(name);
        }
        dir.mtime = now;
        dir.ctime = now;
        let node = inner.node_mut(ino)?;
        node.nlink = node.nlink.saturating_sub(1);
        node.ctime = now;
        Ok((ino, node.nlink == 0))
    }

    fn rmdir(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(name)?;
        let mut inner = self.inner.lock();
        let now = inner.now_sec();
        let ino = {
            let dir = inner.node(parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            *entries.get(name).ok_or(FsError::NotFound)?
        };
        match &inner.node(ino)?.data {
            TmpData::Dir { entries, .. } if !entries.is_empty() => return Err(FsError::NotEmpty),
            TmpData::Dir { .. } => {}
            _ => return Err(FsError::NotADirectory),
        }
        let dir = inner.node_mut(parent)?;
        if let TmpData::Dir { entries, .. } = &mut dir.data {
            entries.remove(name);
        }
        dir.nlink = dir.nlink.saturating_sub(1);
        dir.mtime = now;
        dir.ctime = now;
        let node = inner.node_mut(ino)?;
        node.nlink = 0;
        node.ctime = now;
        Ok((ino, true))
    }

    fn reap_unlinked(&self, ino: u64) -> Result<(), FsError> {
        let mut inner = self.inner.lock();
        if inner.nodes.get(&ino).is_some_and(|n| n.nlink == 0)
            && let Some(removed) = inner.nodes.remove(&ino)
            && let TmpData::File { pages, .. } = removed.data
        {
            inner.used_pages = inner.used_pages.saturating_sub(pages.len());
        }
        Ok(())
    }

    fn rename(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> Result<Option<(u64, bool)>, FsError> {
        if self.read_only {
            return Err(FsError::ReadOnly);
        }
        validate_name(old_name)?;
        validate_name(new_name)?;
        let mut inner = self.inner.lock();
        let now = inner.now_sec();
        let src_ino = {
            let dir = inner.node(old_parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            *entries.get(old_name).ok_or(FsError::NotFound)?
        };
        let dst_ino = {
            let dir = inner.node(new_parent)?;
            let TmpData::Dir { entries, .. } = &dir.data else {
                return Err(FsError::NotADirectory);
            };
            entries.get(new_name).copied()
        };
        if dst_ino == Some(src_ino) {
            return Ok(None);
        }
        let src_is_dir = inner.node(src_ino)?.kind() == NodeKind::Directory;
        if src_is_dir {
            let mut cur = new_parent;
            loop {
                if cur == src_ino {
                    return Err(FsError::InvalidInput);
                }
                if cur == ROOT_INO {
                    break;
                }
                match &inner.node(cur)?.data {
                    TmpData::Dir { parent, .. } => cur = *parent,
                    _ => break,
                }
            }
        }
        let mut replaced = None;
        if let Some(di) = dst_ino {
            let dst_node = inner.node(di)?;
            let dst_is_dir = dst_node.kind() == NodeKind::Directory;
            if src_is_dir && !dst_is_dir {
                return Err(FsError::NotADirectory);
            }
            if !src_is_dir && dst_is_dir {
                return Err(FsError::IsADirectory);
            }
            if let TmpData::Dir { entries, .. } = &dst_node.data
                && !entries.is_empty()
            {
                return Err(FsError::NotEmpty);
            }
            let dn = inner.node_mut(di)?;
            dn.nlink = if dst_is_dir {
                0
            } else {
                dn.nlink.saturating_sub(1)
            };
            dn.ctime = now;
            replaced = Some((di, dn.nlink == 0));
        }
        {
            let old_dir = inner.node_mut(old_parent)?;
            if let TmpData::Dir { entries, .. } = &mut old_dir.data {
                entries.remove(old_name);
            }
            if src_is_dir && (old_parent != new_parent || dst_ino.is_some()) {
                old_dir.nlink = old_dir.nlink.saturating_sub(1);
            }
            old_dir.mtime = now;
            old_dir.ctime = now;
        }
        {
            let new_dir = inner.node_mut(new_parent)?;
            if let TmpData::Dir { entries, .. } = &mut new_dir.data {
                entries.insert(new_name.to_string(), src_ino);
            }
            if src_is_dir && old_parent != new_parent && dst_ino.is_none() {
                new_dir.nlink = new_dir.nlink.saturating_add(1);
            }
            new_dir.mtime = now;
            new_dir.ctime = now;
        }
        if src_is_dir && let TmpData::Dir { parent, .. } = &mut inner.node_mut(src_ino)?.data {
            *parent = new_parent;
        }
        Ok(replaced)
    }

    fn sync(&self) -> Result<(), FsError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicI64, Ordering};

    #[test]
    fn tmpfs_set_owner_and_init_owner_semantics() {
        static CLOCK_SEC: AtomicI64 = AtomicI64::new(100);
        CLOCK_SEC.store(100, Ordering::SeqCst);
        let fs = TmpFs::with_clock(50, FsClock::new(|| (CLOCK_SEC.load(Ordering::SeqCst), 0)));
        let root = fs.root_inode();

        let f = fs.create_file(root, "f", 0o0644).unwrap();
        let suid = fs.create_file(root, "suid", 0o4644).unwrap();
        let setid = fs.create_file(root, "setid", 0o6755).unwrap();
        CLOCK_SEC.store(200, Ordering::SeqCst);
        for (ino, expected_mode, expected_ctime) in [
            (f.ino, 0o0644, 100),
            (suid.ino, 0o0644, 200),
            (setid.ino, 0o0755, 200),
        ] {
            fs.set_owner(ino, None, None).unwrap();
            let stat = fs.stat(ino).unwrap();
            assert_eq!(
                (stat.mode & 0o7777, stat.uid, stat.gid, stat.ctime),
                (expected_mode, 0, 0, expected_ctime),
            );
        }

        fs.set_owner(f.ino, Some(500), Some(501)).unwrap();
        let st1 = fs.stat(f.ino).unwrap();
        assert_eq!(
            (st1.mode & 0o7777, st1.uid, st1.gid, st1.ctime),
            (0o0644, 500, 501, 200)
        );

        // root 修改属主时，按组执行位决定是否清除 S_ISGID。
        fs.set_mode(f.ino, 0o2644).unwrap();
        fs.set_owner(f.ino, Some(500), Some(502)).unwrap();
        assert_eq!(fs.stat(f.ino).unwrap().mode & 0o7777, 0o2644);
        fs.set_mode(f.ino, 0o2654).unwrap();
        fs.set_owner(f.ino, Some(500), Some(503)).unwrap();
        assert_eq!(fs.stat(f.ino).unwrap().mode & 0o7777, 0o0654);

        // init_owner 保留新建文件的 S_ISUID/S_ISGID。
        let f2 = fs.create_file(root, "f2", 0o6755).unwrap();
        fs.init_owner(f2.ino, 600, 601).unwrap();
        let st2 = fs.stat(f2.ino).unwrap();
        assert_eq!((st2.mode & 0o7777, st2.uid, st2.gid), (0o6755, 600, 601));
    }
}
