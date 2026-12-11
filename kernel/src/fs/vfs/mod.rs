//! VFS-001：统一虚拟文件系统（挂载表、路径解析、符号链接、孤儿 inode 延迟回收）与 FD 接口。
//!
//! 架构无关，不依赖具体硬件、页表或架构条件编译。

pub mod ext4_adapter;
pub mod fat32_adapter;
pub mod fd;
pub mod loopdev;
pub mod pseudo;
pub mod tmpfs;

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use bitflags::bitflags;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use spin::{Mutex, MutexGuard, RwLock};

use crate::block::SharedBlockDevice;
use crate::fs::error::FsError;
use crate::fs::ext4::FsClock;
pub use ext4_adapter::Ext4Filesystem;
pub use fat32_adapter::Fat32Filesystem;
pub use fd::{FdTable, OpenFileDescription};
pub use loopdev::{LoopConfig, LoopControl, LoopDevice, LoopInfo, LoopInfo64};
pub use pseudo::{ConsoleIo, DevFs, NullConsole, ProcFs, ProcStateProvider, ProcTaskStatus};
pub use tmpfs::TmpFs;

const MAX_SYMLINK_DEPTH: usize = 40;

pub const MAY_EXEC: u8 = 1;
pub const MAY_WRITE: u8 = 2;
pub const MAY_READ: u8 = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsCreds {
    pub uid: u32,
    pub gid: u32,
    pub groups: Arc<[u32]>,
}

impl Default for FsCreds {
    fn default() -> Self {
        Self::root()
    }
}

impl FsCreds {
    pub fn root() -> Self {
        Self {
            uid: 0,
            gid: 0,
            groups: Arc::from([]),
        }
    }

    pub fn in_group(&self, gid: u32) -> bool {
        self.gid == gid || self.groups.contains(&gid)
    }

    pub(crate) fn mode_without_setid(&self, mode: u16, file_gid: u32) -> u16 {
        let mut mode = mode & !0o4000;
        if mode & 0o2000 != 0 && (mode & 0o0010 != 0 || (self.uid != 0 && !self.in_group(file_gid)))
        {
            mode &= !0o2000;
        }
        mode
    }

    pub fn check_access(&self, meta: &Metadata, mask: u8) -> Result<(), FsError> {
        if mask == 0 {
            return Ok(());
        }
        if self.uid == 0 {
            return if meta.kind != NodeKind::Directory
                && mask & MAY_EXEC != 0
                && meta.mode & 0o111 == 0
            {
                Err(FsError::PermissionDenied)
            } else {
                Ok(())
            };
        }
        let shift = if self.uid == meta.uid {
            6
        } else if self.in_group(meta.gid) {
            3
        } else {
            0
        };
        let triad = ((meta.mode >> shift) & 7) as u8;
        if triad & mask == mask {
            Ok(())
        } else {
            Err(FsError::PermissionDenied)
        }
    }
}

pub(crate) type FsKey = usize;
pub type MountId = u64;

fn fs_instance_key(fs: &Arc<dyn Filesystem>) -> FsKey {
    Arc::as_ptr(fs) as *const () as usize
}

/// 统一 VFS 节点类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    RegularFile,
    Directory,
    Symlink,
    CharDevice,
    BlockDevice,
    Fifo,
    Socket,
}

impl NodeKind {
    pub fn writes_filesystem_data(self) -> bool {
        matches!(self, Self::RegularFile | Self::Directory | Self::Symlink)
    }
}

/// 与 `gnu_dev_makedev` 的编码对称的解码：主设备号取 8 位以上部分，
/// 次设备号低 8 位在 `dev & 0xff`，其余在 `dev >> 12`。
pub fn dev_major(dev: u64) -> u32 {
    (((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff)) as u32
}

pub fn dev_minor(dev: u64) -> u32 {
    ((dev & 0xff) | ((dev >> 12) & !0xff)) as u32
}

/// RV64 asm-generic `struct stat`（128 字节），`st_rdev` 在 32..40。
pub fn stat_bytes(m: &Metadata) -> [u8; 128] {
    let mut data = [0u8; 128];
    data[0..8].copy_from_slice(&m.dev.to_le_bytes());
    data[8..16].copy_from_slice(&m.ino.to_le_bytes());
    data[16..20].copy_from_slice(&u32::from(m.mode).to_le_bytes());
    data[20..24].copy_from_slice(&u32::from(m.nlink).to_le_bytes());
    data[24..28].copy_from_slice(&m.uid.to_le_bytes());
    data[28..32].copy_from_slice(&m.gid.to_le_bytes());
    data[32..40].copy_from_slice(&m.rdev.to_le_bytes());
    data[48..56].copy_from_slice(&m.size.to_le_bytes());
    data[56..60].copy_from_slice(&4096u32.to_le_bytes());
    data[64..72].copy_from_slice(&m.blocks.to_le_bytes());
    for (i, t) in [(72, m.atime), (88, m.mtime), (104, m.ctime)] {
        data[i..i + 8].copy_from_slice(&t.to_le_bytes());
    }
    data
}

/// RV64 asm-generic `struct statx`（256 字节）。`stx_rdev_major/minor` 在
/// 128..132 / 132..136，`stx_dev_major/minor` 在 136..140 / 140..144。
pub fn statx_bytes(m: &Metadata) -> [u8; 256] {
    let mut data = [0u8; 256];
    data[..4].copy_from_slice(&0x7ffu32.to_le_bytes()); // STATX_BASIC_STATS
    data[4..8].copy_from_slice(&4096u32.to_le_bytes());
    data[16..20].copy_from_slice(&u32::from(m.nlink).to_le_bytes());
    data[20..24].copy_from_slice(&m.uid.to_le_bytes());
    data[24..28].copy_from_slice(&m.gid.to_le_bytes());
    data[28..30].copy_from_slice(&m.mode.to_le_bytes());
    data[32..40].copy_from_slice(&m.ino.to_le_bytes());
    data[40..48].copy_from_slice(&m.size.to_le_bytes());
    data[48..56].copy_from_slice(&m.blocks.to_le_bytes());
    for (i, t) in [(64, m.atime), (96, m.ctime), (112, m.mtime)] {
        data[i..i + 8].copy_from_slice(&t.to_le_bytes());
    }
    // 走 stat 和走 statx 的调用方必须拿到同样的设备号。
    data[128..132].copy_from_slice(&dev_major(m.rdev).to_le_bytes());
    data[132..136].copy_from_slice(&dev_minor(m.rdev).to_le_bytes());
    data[136..140].copy_from_slice(&dev_major(m.dev).to_le_bytes());
    data[140..144].copy_from_slice(&dev_minor(m.dev).to_le_bytes());
    data
}

/// 统一 VFS 元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Metadata {
    pub dev: u64,
    pub ino: u64,
    pub kind: NodeKind,
    pub mode: u16,
    /// 字符/块设备的设备号，按 glibc 的 gnu_dev_makedev 编码。普通文件为 0。
    pub rdev: u64,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u16,
    pub size: u64,
    pub blocks: u64,
    pub atime: i64,
    pub mtime: i64,
    pub ctime: i64,
}

/// 挂载实例的容量和 inode 计数。无块设备的伪文件系统没有可分配的磁盘块。
#[derive(Debug, Default)]
pub struct FsStats {
    pub magic: u64,
    pub block_size: u64,
    pub blocks: u64,
    pub free: u64,
    pub available: u64,
    pub inodes: u64,
    pub free_inodes: u64,
    pub id: u64,
    pub read_only: bool,
    pub nosuid: bool,
}

impl FsStats {
    pub fn devtmpfs() -> Self {
        Self::pseudo(0x0102_1994, 2, false)
    }

    pub fn pseudo(magic: u64, id: u64, read_only: bool) -> Self {
        Self {
            magic,
            block_size: 4096,
            id,
            read_only,
            ..Default::default()
        }
    }
}

/// 当前 VFS 以整秒表示文件时间；Now 由挂载时注入的时钟提供。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FileTime {
    Set(i64),
    Now,
    Omit,
}

/// 统一 VFS 目录项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub ino: u64,
    pub kind: NodeKind,
    pub name: String,
}

/// 文件偏移定位基准。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekFrom {
    Start(u64),
    Current(i64),
    End(i64),
}

bitflags! {
    /// 打开标志位（对齐 Linux/POSIX 语义）。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct OpenFlags: u32 {
        const RDONLY    = 0;
        const WRONLY    = 1 << 0;
        const RDWR      = 1 << 1;
        const CREAT     = 1 << 2;
        const EXCL      = 1 << 3;
        const TRUNC     = 1 << 4;
        const APPEND    = 1 << 5;
        const DIRECTORY = 1 << 6;
        const PATH      = 1 << 7;
        const NOFOLLOW  = 1 << 8;
        const CLOEXEC   = 1 << 9;
    }
}

/// 统一文件系统后端抽象（Ext4、FAT32、DevFs、ProcFs 均实现此接口）。
/// `/proc/<pid>/fd/<n>` 等魔法符号链接的跳转目标（对齐 Linux `nd_jump_link`）。
pub enum MagicLinkTarget {
    /// 跳转到真实 VFS 打开文件描述（即使原路径已 `unlink`/`rename` 仍保留原 inode 身份）。
    VfsNode(Arc<OpenFileDescription>),
    /// 指向非 VFS 内核对象（pipe/socketpair/eventfd/timerfd/epoll），交由进程层按 `(pid, fd)` 接管。
    NonVfsFd(Option<u64>, usize),
}

pub trait Filesystem: Send + Sync {
    /// 若节点是块设备，返回其共享块设备句柄供用户态 `mount` 打开。
    fn block_device(&self, _ino: u64) -> Option<Arc<dyn SharedBlockDevice>> {
        None
    }

    /// 若节点是 `/dev/loop<n>` 回环块设备，返回其设备句柄供 `LOOP_*` ioctl 使用。
    fn loop_device(&self, _ino: u64) -> Option<Arc<LoopDevice>> {
        None
    }

    /// 若节点是 `/dev/loop-control`，返回控制器句柄供 `LOOP_CTL_*` ioctl 使用。
    fn loop_control(&self, _ino: u64) -> Option<&LoopControl> {
        None
    }

    /// 串口输入来自外部设备，调度器等待时仍需检查新字节。
    fn console_io(&self, _ino: u64) -> Option<&dyn ConsoleIo> {
        None
    }

    /// 已完成的 512 字节读、写扇区数，供进程资源统计使用。
    fn io_sectors(&self) -> (u64, u64) {
        (0, 0)
    }
    fn name(&self) -> &'static str;
    fn is_read_only(&self) -> bool {
        false
    }
    fn stats(&self) -> Result<FsStats, FsError> {
        Err(FsError::Unsupported)
    }
    fn set_times(&self, _ino: u64, _times: [FileTime; 2]) -> Result<(), FsError> {
        Err(if self.is_read_only() {
            FsError::ReadOnly
        } else {
            FsError::Unsupported
        })
    }
    fn set_mode(&self, _ino: u64, _mode: u16) -> Result<(), FsError> {
        Err(if self.is_read_only() {
            FsError::ReadOnly
        } else {
            FsError::Unsupported
        })
    }
    fn set_owner(&self, ino: u64, uid: Option<u32>, gid: Option<u32>) -> Result<(), FsError> {
        self.set_owner_as(ino, uid, gid, &FsCreds::root())
    }
    fn set_owner_as(
        &self,
        _ino: u64,
        _uid: Option<u32>,
        _gid: Option<u32>,
        _creds: &FsCreds,
    ) -> Result<(), FsError> {
        Err(if self.is_read_only() {
            FsError::ReadOnly
        } else {
            FsError::Unsupported
        })
    }
    /// 新建节点后初始化属主/属组（不触发 `chown(2)` 的 SUID/SGID 清除）。
    fn init_owner(&self, _ino: u64, _uid: u32, _gid: u32) -> Result<(), FsError> {
        Err(if self.is_read_only() {
            FsError::ReadOnly
        } else {
            FsError::Unsupported
        })
    }
    fn root_inode(&self) -> u64;
    fn stat(&self, ino: u64) -> Result<Metadata, FsError>;
    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError>;
    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError>;
    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError>;
    fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError>;
    /// 原子追加写入文件末尾，返回 `(新文件末尾偏移, 写入字节数)`。
    fn append_at(&self, ino: u64, data: &[u8]) -> Result<(u64, usize), FsError> {
        let end = self.stat(ino)?.size;
        let n = self.write_at(ino, end, data)?;
        Ok((end.saturating_add(n as u64), n))
    }
    fn truncate(&self, ino: u64, size: u64) -> Result<(), FsError>;
    fn fallocate(&self, _ino: u64, _mode: u32, _offset: u64, _len: u64) -> Result<(), FsError> {
        if self.is_read_only() {
            Err(FsError::ReadOnly)
        } else {
            Err(FsError::Unsupported)
        }
    }
    fn create_file(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError>;
    fn create_special(
        &self,
        _parent: u64,
        _name: &str,
        _kind: NodeKind,
        _mode: u16,
    ) -> Result<Metadata, FsError> {
        if self.is_read_only() {
            Err(FsError::ReadOnly)
        } else {
            Err(FsError::Unsupported)
        }
    }
    fn create_dir(&self, parent: u64, name: &str, mode: u16) -> Result<Metadata, FsError>;
    fn create_symlink(&self, parent: u64, name: &str, target: &str) -> Result<Metadata, FsError>;
    fn read_symlink(&self, ino: u64) -> Result<String, FsError>;
    /// 若符号链接为魔法链接（如 `/proc/<pid>/fd/<n>`），返回直接跳转目标而非按路径字符串重解析。
    fn magic_link_target(&self, _ino: u64) -> Result<Option<MagicLinkTarget>, FsError> {
        Ok(None)
    }
    /// 非 `O_PATH` 打开节点时的附加权限/状态校验（如 `/proc/<pid>/{maps,fd}` 的 ptrace-read 校验）。
    fn on_open(&self, _ino: u64, _flags: OpenFlags) -> Result<(), FsError> {
        Ok(())
    }
    fn hard_link(&self, target: u64, parent: u64, name: &str) -> Result<Metadata, FsError>;
    /// 返回 `(unlinked_ino, requires_reap)`。
    fn unlink(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError>;
    /// 返回 `(removed_ino, requires_reap)`。
    fn rmdir(&self, parent: u64, name: &str) -> Result<(u64, bool), FsError>;
    fn reap_unlinked(&self, ino: u64) -> Result<(), FsError>;
    /// 返回被替换目标的 `(replaced_ino, requires_reap)`。
    fn rename(
        &self,
        old_parent: u64,
        old_name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> Result<Option<(u64, bool)>, FsError>;
    fn sync(&self) -> Result<(), FsError>;
    /// 卸载后端前的持久化与清理；默认执行 `sync()`。
    fn unmount(&self) -> Result<(), FsError> {
        self.sync()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum MountAttachment {
    Root,
    HostNode {
        parent_mount_id: MountId,
        host_ino: u64,
    },
    VirtualChild {
        parent_mount_id: MountId,
        name: String,
    },
}

impl MountAttachment {
    fn parent_id(&self) -> Option<MountId> {
        match *self {
            Self::Root => None,
            Self::HostNode {
                parent_mount_id, ..
            }
            | Self::VirtualChild {
                parent_mount_id, ..
            } => Some(parent_mount_id),
        }
    }

    fn remap_parent(&mut self, ids: &BTreeMap<MountId, MountId>) {
        match self {
            Self::Root => {}
            Self::HostNode {
                parent_mount_id, ..
            }
            | Self::VirtualChild {
                parent_mount_id, ..
            } => *parent_mount_id = ids[parent_mount_id],
        }
    }
}

pub struct Mount {
    pub(crate) id: MountId,
    pub(crate) fs_key: FsKey,
    pub(crate) fs: Arc<dyn Filesystem>,
    pub(crate) root_ino: u64,
    pub(crate) root_kind: NodeKind,
    read_only: AtomicBool,
    nosuid: AtomicBool,
    writable_files: AtomicUsize,
    pins_root: bool,
    pub(crate) backing_dev: Option<usize>,
    pub(crate) attachment: MountAttachment,
    pub(crate) mount_point_hint: String,
    pub(crate) core: Weak<SharedVfsCore>,
    namespace: Weak<MountNamespace>,
    // 虚拟挂载点及单文件挂载点需要记录宿主目录 inode。
    attachment_parent_ino: Option<u64>,
    // 显式卸载的 Drop 在调用方持有 op_lock 时运行。
    unmounted_explicitly: AtomicBool,
}

impl Mount {
    fn clear_suid_sgid_if_unprivileged(
        &self,
        ino: u64,
        kind: NodeKind,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        if creds.uid == 0 || kind != NodeKind::RegularFile {
            return Ok(());
        }
        let meta = self.fs.stat(ino)?;
        let mode = creds.mode_without_setid(meta.mode, meta.gid);
        if mode != meta.mode {
            self.check_writable()?;
            self.fs.set_mode(ino, mode & 0o7777)?;
        }
        Ok(())
    }

    fn register(self, core: &SharedVfsCore) -> Arc<Self> {
        *core.active_fs_mounts.lock().entry(self.fs_key).or_default() += 1;
        if let Some(dev) = self.backing_dev {
            core.active_backing_devices.lock().insert(dev, self.fs_key);
        }
        if self.pins_root {
            core.acquire_open_inode(self.fs_key, self.root_ino);
        }
        Arc::new(self)
    }

    fn unregister_mount_count(&self, core: &SharedVfsCore) -> bool {
        decrement_mount_count(&mut core.active_fs_mounts.lock(), self.fs_key)
    }

    fn release_root(&self, core: &SharedVfsCore) {
        if self.pins_root {
            core.release_open_inode_locked(self.fs_key, self.root_ino, &self.fs);
        }
    }

    fn clone_attached(
        &self,
        core: &SharedVfsCore,
        ids: &BTreeMap<MountId, MountId>,
        namespace: &Weak<MountNamespace>,
        mount_point_hint: String,
        backing_dev: Option<usize>,
    ) -> Arc<Self> {
        let mut attachment = self.attachment.clone();
        attachment.remap_parent(ids);
        Self {
            id: ids[&self.id],
            fs_key: self.fs_key,
            fs: self.fs.clone(),
            root_ino: self.root_ino,
            root_kind: self.root_kind,
            read_only: AtomicBool::new(self.read_only.load(Ordering::Relaxed)),
            nosuid: AtomicBool::new(self.is_nosuid()),
            writable_files: AtomicUsize::new(0),
            pins_root: self.pins_root,
            backing_dev,
            attachment,
            mount_point_hint,
            core: self.core.clone(),
            namespace: namespace.clone(),
            attachment_parent_ino: self.attachment_parent_ino,
            unmounted_explicitly: AtomicBool::new(false),
        }
        .register(core)
    }

    fn active_namespace(&self) -> Option<Arc<MountNamespace>> {
        let ns = self.namespace.upgrade()?;
        (!self.unmounted_explicitly.load(Ordering::Relaxed) && ns.contains_mount(self.id))
            .then_some(ns)
    }

    pub fn is_nosuid(&self) -> bool {
        self.nosuid.load(Ordering::Relaxed)
    }

    pub fn effective_read_only(&self) -> bool {
        self.read_only.load(Ordering::Relaxed) || self.fs.is_read_only()
    }

    fn check_writable(&self) -> Result<(), FsError> {
        if self.effective_read_only() {
            Err(FsError::ReadOnly)
        } else {
            Ok(())
        }
    }

    fn set_times_as(&self, ino: u64, times: [FileTime; 2], creds: &FsCreds) -> Result<(), FsError> {
        self.check_writable()?;
        let meta = self.fs.stat(ino)?;
        if creds.uid != 0 && creds.uid != meta.uid {
            if times != [FileTime::Now; 2] {
                return Err(FsError::NotPermitted);
            }
            creds.check_access(&meta, MAY_WRITE)?;
        }
        self.fs.set_times(ino, times)
    }

    fn stats(&self) -> Result<FsStats, FsError> {
        let mut stats = self.fs.stats()?;
        stats.read_only |= self.effective_read_only();
        stats.nosuid |= self.is_nosuid();
        Ok(stats)
    }
}

fn decrement_mount_count(counts: &mut BTreeMap<usize, usize>, key: usize) -> bool {
    let count = counts.get_mut(&key).expect("unregistered mount");
    *count -= 1;
    if *count == 0 {
        counts.remove(&key);
        true
    } else {
        false
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        if let Some(core) = self.core.upgrade() {
            if self.unmounted_explicitly.load(Ordering::Relaxed) {
                if self.unregister_mount_count(&core)
                    && !core.pending_unmounts.lock().contains_key(&self.fs_key)
                {
                    core.release_backing_devices_for_fs(self.fs_key);
                }
                return;
            }
            {
                let _op = core.op_lock.lock();
                self.release_root(&core);
                if self.unregister_mount_count(&core) {
                    if self.attachment == MountAttachment::Root {
                        // 启动根盘由传入 Vfs::with_clock 的调用方负责显式卸载。
                        let _ = core.reap_pending_locked(Some(self.fs_key));
                        core.release_backing_devices_for_fs(self.fs_key);
                    } else if core.reap_pending_locked(Some(self.fs_key)).is_ok()
                        && self.fs.unmount().is_ok()
                    {
                        // 仅在孤儿回收与后端卸载均成功后释放底层设备并入队 AUTOCLEAR。
                        core.release_backing_devices_for_fs(self.fs_key);
                    } else {
                        // 回收或卸载失败：保留底层设备占用并登记待重试卸载，避免丢失未刷盘数据或泄露占用态。
                        core.pending_unmounts
                            .lock()
                            .insert(self.fs_key, self.fs.clone());
                    }
                }
            }
            core.drain_pending_autoclear();
        }
    }
}

#[derive(Default)]
struct OpenInodeState {
    open_count: usize,
    pending_reap: bool,
    pending_fs: Option<Arc<dyn Filesystem>>,
}

type LoopAutoclearEntry = (FsKey, u64, Weak<LoopDevice>);
type PendingAutoclear = (FsKey, u64, Weak<LoopDevice>, u64);

pub struct SharedVfsCore {
    clock: FsClock,
    // 先取 op_lock，再访问挂载表或打开 inode 表。后端调用不持有挂载表锁。
    op_lock: Mutex<()>,
    next_ns_id: AtomicU64,
    next_mount_id: AtomicU64,
    active_fs_mounts: Mutex<BTreeMap<FsKey, usize>>,
    active_backing_devices: Mutex<BTreeMap<usize, FsKey>>,
    open_inodes: Mutex<BTreeMap<(FsKey, u64), OpenInodeState>>,
    pending_unmounts: Mutex<BTreeMap<FsKey, Arc<dyn Filesystem>>>,
    loop_autoclear: Mutex<BTreeMap<usize, LoopAutoclearEntry>>,
    pending_autoclear: Mutex<Vec<PendingAutoclear>>,
}

impl SharedVfsCore {
    fn next_mount_id(&self) -> MountId {
        self.next_mount_id.fetch_add(1, Ordering::Relaxed)
    }

    fn release_backing_devices_for_fs(&self, target_fs_key: FsKey) {
        let mut released_devs = Vec::new();
        self.active_backing_devices.lock().retain(|&dev, fs_key| {
            if *fs_key == target_fs_key {
                released_devs.push(dev);
                false
            } else {
                true
            }
        });
        for dev in released_devs {
            self.queue_autoclear_if_idle(dev);
        }
    }

    /// 重试隐式 `Mount::drop` 时因临时 I/O 失败而延迟的孤儿回收与卸载，成功后释放底层设备并入队 AUTOCLEAR。
    fn retry_pending_unmounts_locked(&self) -> Result<(), FsError> {
        let pending: Vec<(FsKey, Arc<dyn Filesystem>)> = self
            .pending_unmounts
            .lock()
            .iter()
            .map(|(&k, fs)| (k, fs.clone()))
            .collect();
        let mut first_err: Option<FsError> = None;
        for (fs_key, fs) in pending {
            if let Err(err) = self.reap_pending_locked(Some(fs_key)) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
                continue;
            }
            match fs.unmount() {
                Ok(()) => {
                    self.pending_unmounts.lock().remove(&fs_key);
                    self.release_backing_devices_for_fs(fs_key);
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            Err(err)
        } else {
            Ok(())
        }
    }

    fn register_loop_autoclear(&self, fs_key: FsKey, ino: u64, dev: &Arc<LoopDevice>) {
        self.loop_autoclear
            .lock()
            .insert(dev.dev_key(), (fs_key, ino, Arc::downgrade(dev)));
    }

    fn unregister_loop_autoclear(&self, dev_key: usize) {
        self.loop_autoclear.lock().remove(&dev_key);
    }

    fn queue_autoclear_if_idle(&self, dev_key: usize) {
        let candidate = {
            let mut hooks = self.loop_autoclear.lock();
            if let Some((fs_key, ino, weak_dev)) = hooks.get(&dev_key) {
                let Some(dev) = weak_dev.upgrade() else {
                    hooks.remove(&dev_key);
                    return;
                };
                let open = self
                    .open_inodes
                    .lock()
                    .get(&(*fs_key, *ino))
                    .map_or(0, |s| s.open_count);
                let mounted = self.active_backing_devices.lock().contains_key(&dev_key);
                if open == 0 && !mounted && dev.autoclear_enabled() {
                    let expected_gen = dev.bind_gen();
                    hooks
                        .remove(&dev_key)
                        .map(|(fk, i, wd)| (fk, i, wd, expected_gen))
                } else if !dev.is_bound() || !dev.autoclear_enabled() {
                    hooks.remove(&dev_key);
                    None
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(item) = candidate {
            self.pending_autoclear.lock().push(item);
        }
    }

    /// 必须在释放 `op_lock` 之后调用：在 `op_lock` 内复查条件并原子取出 `backing`，
    /// 释放 `op_lock` 后再 `drop(backing)`，避免竞态与关闭 `backing` 重入 `op_lock` 死锁。
    fn drain_pending_autoclear(&self) {
        loop {
            let batch: Vec<PendingAutoclear> = {
                let mut pending = self.pending_autoclear.lock();
                if pending.is_empty() {
                    break;
                }
                core::mem::take(&mut *pending)
            };
            for (fs_key, ino, weak_dev, expected_gen) in batch {
                let old_backing = {
                    let _op = self.op_lock.lock();
                    let Some(dev) = weak_dev.upgrade() else {
                        continue;
                    };
                    let open = self
                        .open_inodes
                        .lock()
                        .get(&(fs_key, ino))
                        .map_or(0, |s| s.open_count);
                    let mounted = self
                        .active_backing_devices
                        .lock()
                        .contains_key(&dev.dev_key());
                    if open == 0 && !mounted {
                        dev.take_backing_if_autoclear(expected_gen)
                    } else {
                        if dev.autoclear_enabled() {
                            self.register_loop_autoclear(fs_key, ino, &dev);
                        }
                        None
                    }
                };
                drop(old_backing);
            }
        }
    }

    fn acquire_open_inode(&self, fs_key: FsKey, ino: u64) {
        let mut map = self.open_inodes.lock();
        let state = map.entry((fs_key, ino)).or_default();
        state.open_count = state.open_count.saturating_add(1);
    }

    fn release_open_inode(&self, fs_key: FsKey, ino: u64, fs: &Arc<dyn Filesystem>) {
        {
            let _op = self.op_lock.lock();
            self.release_open_inode_locked(fs_key, ino, fs);
            if let Some(loop_dev) = fs.loop_device(ino)
                && loop_dev.autoclear_enabled()
            {
                self.register_loop_autoclear(fs_key, ino, &loop_dev);
                self.queue_autoclear_if_idle(loop_dev.dev_key());
            }
        }
        self.drain_pending_autoclear();
    }

    fn release_open_inode_locked(&self, fs_key: FsKey, ino: u64, fs: &Arc<dyn Filesystem>) {
        let should_reap = {
            let mut map = self.open_inodes.lock();
            if let Some(state) = map.get_mut(&(fs_key, ino)) {
                state.open_count = state.open_count.saturating_sub(1);
                if state.open_count == 0 {
                    if state.pending_reap {
                        state.pending_fs = Some(fs.clone());
                        true
                    } else {
                        map.remove(&(fs_key, ino));
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        };
        if should_reap && fs.reap_unlinked(ino).is_ok() {
            let mut map = self.open_inodes.lock();
            if let Some(state) = map.get(&(fs_key, ino))
                && state.open_count == 0
                && state.pending_reap
            {
                map.remove(&(fs_key, ino));
            }
        }
        // 若 `reap_unlinked` 因临时 I/O 失败，保留 `open_count == 0, pending_reap == true`，
        // 由后续 `sync_all()` / `umount()` 重试并向上传播错误。
    }

    fn handle_unlinked_inode(
        &self,
        fs_key: FsKey,
        ino: u64,
        requires_reap: bool,
        fs: &Arc<dyn Filesystem>,
    ) -> Result<(), FsError> {
        if !requires_reap {
            return Ok(());
        }
        let reap_now = {
            let mut map = self.open_inodes.lock();
            let state = map.entry((fs_key, ino)).or_default();
            state.pending_reap = true;
            state.pending_fs = Some(fs.clone());
            state.open_count == 0
        };
        if reap_now {
            fs.reap_unlinked(ino)?;
            let mut map = self.open_inodes.lock();
            if let Some(state) = map.get(&(fs_key, ino))
                && state.open_count == 0
                && state.pending_reap
            {
                map.remove(&(fs_key, ino));
            }
        }
        Ok(())
    }

    /// 重试所有尚待回收且无打开引用的孤儿 inode（可按 `filter_fs_key` 限定后端）。
    fn reap_pending_locked(&self, filter_fs_key: Option<FsKey>) -> Result<(), FsError> {
        let candidates: Vec<(FsKey, u64, Arc<dyn Filesystem>)> = {
            let map = self.open_inodes.lock();
            map.iter()
                .filter_map(|(&(k, ino), st)| {
                    if st.open_count == 0
                        && st.pending_reap
                        && filter_fs_key.is_none_or(|target| target == k)
                    {
                        st.pending_fs.as_ref().map(|fs| (k, ino, fs.clone()))
                    } else {
                        None
                    }
                })
                .collect()
        };

        let mut first_err: Option<FsError> = None;
        for (k, ino, fs) in candidates {
            match fs.reap_unlinked(ino) {
                Ok(()) => {
                    let mut map = self.open_inodes.lock();
                    if let Some(st) = map.get(&(k, ino))
                        && st.open_count == 0
                        && st.pending_reap
                    {
                        map.remove(&(k, ino));
                    }
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            Err(err)
        } else {
            Ok(())
        }
    }
}

pub struct MountNamespace {
    id: u64,
    cloned_from: Option<(u64, BTreeMap<MountId, MountId>)>,
    // mounts 先于 core 释放，以便最后一个 Mount 注销并清理后端。
    mounts: RwLock<Vec<Arc<Mount>>>,
    core: Arc<SharedVfsCore>,
}

impl MountNamespace {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn core(&self) -> &Arc<SharedVfsCore> {
        &self.core
    }

    pub fn clone_namespace(&self) -> Arc<Self> {
        let _op = self.core.op_lock.lock();
        let mounts = self.mounts.read();
        let ids: BTreeMap<_, _> = mounts
            .iter()
            .map(|mount| (mount.id, self.core.next_mount_id()))
            .collect();
        Arc::new_cyclic(|namespace| {
            let cloned = mounts
                .iter()
                .map(|mount| {
                    mount.clone_attached(
                        &self.core,
                        &ids,
                        namespace,
                        mount.mount_point_hint.clone(),
                        mount.backing_dev,
                    )
                })
                .collect();
            Self {
                id: self.core.next_ns_id.fetch_add(1, Ordering::Relaxed),
                cloned_from: Some((self.id, ids)),
                mounts: RwLock::new(cloned),
                core: self.core.clone(),
            }
        })
    }

    pub fn contains_mount(&self, id: MountId) -> bool {
        self.mounts.read().iter().any(|mount| mount.id == id)
    }

    fn mount_by_id(&self, id: MountId) -> Result<Arc<Mount>, FsError> {
        self.mounts
            .read()
            .iter()
            .find(|mount| mount.id == id)
            .cloned()
            .ok_or(FsError::NotFound)
    }

    fn host_mount(&self, parent_id: MountId, ino: u64) -> Option<Arc<Mount>> {
        let attachment = MountAttachment::HostNode {
            parent_mount_id: parent_id,
            host_ino: ino,
        };
        self.mounts
            .read()
            .iter()
            .rev()
            .find(|mount| mount.attachment == attachment)
            .cloned()
    }

    fn virtual_mount(&self, parent_id: MountId, ino: u64, name: &str) -> Option<Arc<Mount>> {
        self.mounts
            .read()
            .iter()
            .rev()
            .find(|mount| {
                mount.attachment_parent_ino == Some(ino)
                    && matches!(&mount.attachment, MountAttachment::VirtualChild {
                        parent_mount_id, name: child_name
                    } if *parent_mount_id == parent_id && child_name == name)
            })
            .cloned()
    }

    fn enter_topmost_mount(&self, node: &mut ResolvedNode) -> Result<(), FsError> {
        while let Some(mount) = self.host_mount(node.mount.id, node.meta.ino) {
            node.set_mount_root(mount)?;
        }
        Ok(())
    }

    fn attachment_in_subtree(
        child: &Mount,
        parent: &Mount,
        target: Metadata,
    ) -> Result<bool, FsError> {
        let point = match child.attachment {
            MountAttachment::HostNode {
                parent_mount_id,
                host_ino,
            } if parent_mount_id == parent.id => {
                if host_ino == target.ino {
                    return Ok(true);
                }
                child.attachment_parent_ino.unwrap_or(host_ino)
            }
            MountAttachment::VirtualChild {
                parent_mount_id, ..
            } if parent_mount_id == parent.id => {
                child.attachment_parent_ino.unwrap_or(parent.root_ino)
            }
            _ => return Ok(false),
        };
        if target.kind != NodeKind::Directory {
            return Ok(false);
        }
        let mut ino = point;
        let mut visited = BTreeSet::new();
        loop {
            if ino == target.ino {
                return Ok(true);
            }
            if ino == parent.root_ino {
                return Ok(false);
            }
            if !visited.insert(ino) {
                return Err(FsError::Corrupted);
            }
            ino = parent_inode(parent, ino)?;
        }
    }

    fn has_mount_in_subtree(&self, mount: &Mount, target: Metadata) -> Result<bool, FsError> {
        let mounts = self.mounts.read().clone();
        for child in &mounts {
            if Self::attachment_in_subtree(child, mount, target)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn augment_dir_with_mounts(&self, mount: &Mount, ino: u64, entries: &mut Vec<DirEntry>) {
        let mounts = self.mounts.read();
        let top = |mut mount_id, mut ino| {
            let mut result = None;
            while let Some(child) = mounts.iter().rev().find(|child| {
                child.attachment
                    == MountAttachment::HostNode {
                        parent_mount_id: mount_id,
                        host_ino: ino,
                    }
            }) {
                result = Some(child);
                mount_id = child.id;
                ino = child.root_ino;
            }
            result
        };
        for entry in entries
            .iter_mut()
            .filter(|e| e.name != "." && e.name != "..")
        {
            if let Some(child) = top(mount.id, entry.ino) {
                entry.ino = child.root_ino;
                entry.kind = child.root_kind;
            }
        }
        for child in mounts.iter().rev() {
            if let MountAttachment::VirtualChild {
                parent_mount_id,
                name,
            } = &child.attachment
                && *parent_mount_id == mount.id
                && child.attachment_parent_ino == Some(ino)
                && !entries.iter().any(|entry| entry.name == *name)
            {
                let child = top(child.id, child.root_ino).unwrap_or(child);
                entries.push(DirEntry {
                    ino: child.root_ino,
                    kind: child.root_kind,
                    name: name.clone(),
                });
            }
        }
    }
}

fn parent_inode(mount: &Mount, ino: u64) -> Result<u64, FsError> {
    let parent = mount.fs.lookup(ino, "..")?.ok_or(FsError::NotFound)?.ino;
    if parent == ino {
        return Err(FsError::NotFound);
    }
    Ok(parent)
}

#[derive(Clone, Copy)]
pub enum PathBase<'a> {
    Root,
    Path(&'a str),
    Dir(&'a Arc<OpenFileDescription>),
}

impl<'a> From<&'a str> for PathBase<'a> {
    fn from(path: &'a str) -> Self {
        if path == "/" {
            Self::Root
        } else {
            Self::Path(path)
        }
    }
}

impl<'a> From<&'a Arc<OpenFileDescription>> for PathBase<'a> {
    fn from(dir: &'a Arc<OpenFileDescription>) -> Self {
        Self::Dir(dir)
    }
}

struct PathOperation<'a, const N: usize> {
    // 末尾引用可能触发 Mount::drop，再次取得 op_lock。
    // 先释放锁，再释放临时持有的命名空间。
    _lock: MutexGuard<'a, ()>,
    _namespaces: [Option<Arc<MountNamespace>>; N],
}

struct ResolvedNode {
    mount: Arc<Mount>,
    meta: Metadata,
    parent_ino: Option<u64>,
    parent_meta: Option<Metadata>,
    abs_path: String,
}

impl ResolvedNode {
    fn pop_path_hint(&mut self) {
        let len = self.abs_path.rfind('/').unwrap_or(0).max(1);
        self.abs_path.truncate(len);
    }

    fn set_mount_root(&mut self, mount: Arc<Mount>) -> Result<(), FsError> {
        self.meta = mount.fs.stat(mount.root_ino)?;
        self.parent_ino = None;
        if self.meta.kind == NodeKind::Directory {
            self.parent_meta = None;
        }
        self.mount = mount;
        Ok(())
    }
}

enum WalkOutcome {
    Found(ResolvedNode),
    MissingLeaf {
        parent: ResolvedNode,
        name: String,
        trailing_slash: bool,
    },
}

/// 统一 VFS 入口，管理挂载表、路径解析、文件打开与生命周期。
#[derive(Clone)]
pub struct Vfs {
    ns: Arc<MountNamespace>,
}

impl Vfs {
    pub fn new(root_fs: Arc<dyn Filesystem>) -> Self {
        Self::with_clock(root_fs, FsClock::default())
    }

    pub fn with_clock(root_fs: Arc<dyn Filesystem>, clock: FsClock) -> Self {
        Self::with_clock_and_root_device(root_fs, clock, None)
    }

    pub fn with_clock_and_root_device(
        root_fs: Arc<dyn Filesystem>,
        clock: FsClock,
        backing_dev: Option<&Arc<dyn SharedBlockDevice>>,
    ) -> Self {
        let core = Arc::new(SharedVfsCore {
            clock,
            op_lock: Mutex::new(()),
            next_ns_id: AtomicU64::new(2),
            next_mount_id: AtomicU64::new(1),
            active_fs_mounts: Mutex::new(BTreeMap::new()),
            active_backing_devices: Mutex::new(BTreeMap::new()),
            open_inodes: Mutex::new(BTreeMap::new()),
            pending_unmounts: Mutex::new(BTreeMap::new()),
            loop_autoclear: Mutex::new(BTreeMap::new()),
            pending_autoclear: Mutex::new(Vec::new()),
        });
        Self::from_namespace(Arc::new_cyclic(|namespace| {
            let root = Self::new_mount(
                &core,
                namespace,
                root_fs,
                (MountAttachment::Root, None),
                backing_dev.map(|dev| Arc::as_ptr(dev) as *const () as usize),
                (false, false),
                "/".into(),
            );
            MountNamespace {
                id: 1,
                cloned_from: None,
                mounts: RwLock::new(alloc::vec![root]),
                core,
            }
        }))
    }

    pub fn from_namespace(ns: Arc<MountNamespace>) -> Self {
        Self { ns }
    }

    pub fn namespace(&self) -> &Arc<MountNamespace> {
        &self.ns
    }

    pub fn clone_namespace(&self) -> Self {
        Self::from_namespace(self.ns.clone_namespace())
    }

    pub fn clock(&self) -> FsClock {
        self.ns.core.clock
    }

    fn lock_paths<const N: usize>(&self, bases: [PathBase<'_>; N]) -> PathOperation<'_, N> {
        let namespaces = bases.map(|base| match base {
            PathBase::Dir(dir) => dir.mount.namespace.upgrade(),
            _ => None,
        });
        PathOperation {
            _lock: self.ns.core.op_lock.lock(),
            _namespaces: namespaces,
        }
    }

    fn new_mount(
        core: &Arc<SharedVfsCore>,
        namespace: &Weak<MountNamespace>,
        fs: Arc<dyn Filesystem>,
        location: (MountAttachment, Option<u64>),
        backing_dev: Option<usize>,
        flags: (bool, bool),
        mount_point_hint: String,
    ) -> Arc<Mount> {
        let (attachment, attachment_parent_ino) = location;
        let (read_only, nosuid) = flags;
        Mount {
            id: core.next_mount_id(),
            fs_key: fs_instance_key(&fs),
            root_ino: fs.root_inode(),
            root_kind: NodeKind::Directory,
            read_only: AtomicBool::new(read_only),
            nosuid: AtomicBool::new(nosuid),
            writable_files: AtomicUsize::new(0),
            pins_root: false,
            fs,
            backing_dev,
            attachment,
            mount_point_hint,
            core: Arc::downgrade(core),
            namespace: namespace.clone(),
            attachment_parent_ino,
            unmounted_explicitly: AtomicBool::new(false),
        }
        .register(core)
    }

    /// 内核挂载允许在同一宿主目录叠挂，也可补出缺失的目录。
    pub fn mount(&self, mount_point: &str, fs: Arc<dyn Filesystem>) -> Result<(), FsError> {
        let _op = self.ns.core.op_lock.lock();
        if !mount_point.starts_with('/') {
            return Err(FsError::InvalidInput);
        }
        if mount_point.trim_end_matches('/').is_empty() {
            return Err(FsError::Busy);
        }
        let (parent, name) = self.resolve_parent_and_name("/", mount_point, &FsCreds::root())?;
        let hint = child_abs_path(&parent.abs_path, &name);
        let parent_mount_id = parent.mount.id;
        if self
            .ns
            .virtual_mount(parent_mount_id, parent.meta.ino, &name)
            .is_some()
        {
            return Err(FsError::Busy);
        }
        let location = match parent.mount.fs.lookup(parent.meta.ino, &name)? {
            Some(existing) => {
                if existing.kind != NodeKind::Directory {
                    return Err(FsError::NotADirectory);
                }
                if self.ns.host_mount(parent_mount_id, existing.ino).is_none()
                    && self.ns.has_mount_in_subtree(&parent.mount, existing)?
                {
                    return Err(FsError::Busy);
                }
                (
                    MountAttachment::HostNode {
                        parent_mount_id,
                        host_ino: existing.ino,
                    },
                    None,
                )
            }
            None => (
                MountAttachment::VirtualChild {
                    parent_mount_id,
                    name,
                },
                Some(parent.meta.ino),
            ),
        };
        let mount = Self::new_mount(
            &self.ns.core,
            &Arc::downgrade(&self.ns),
            fs,
            location,
            None,
            (false, false),
            hint,
        );
        self.ns.mounts.write().push(mount);
        Ok(())
    }

    /// 解析 `/dev/...` 块设备节点，供用户态 `mount` 使用。
    pub fn open_block_device<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
    ) -> Result<Arc<dyn SharedBlockDevice>, FsError> {
        self.open_block_device_as(cwd, path, &FsCreds::root())
    }

    pub fn open_block_device_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        creds: &FsCreds,
    ) -> Result<Arc<dyn SharedBlockDevice>, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, path, true, creds)?;
        if node.meta.kind != NodeKind::BlockDevice {
            return Err(FsError::NotBlockDevice);
        }
        node.mount
            .fs
            .block_device(node.meta.ino)
            .ok_or(FsError::NoDevice)
    }

    /// 用户态 `mount`：先校验挂载点目录与底层设备可用性，再构造文件系统实例并登记挂载表。
    pub fn mount_existing_with<'a, F>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        backing_dev: Option<usize>,
        build_fs: F,
    ) -> Result<(), isize>
    where
        F: FnOnce() -> Result<Arc<dyn Filesystem>, isize>,
    {
        self.mount_existing_with_as(cwd, target, backing_dev, build_fs, &FsCreds::root())
    }

    pub fn mount_existing_with_as<'a, F>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        backing_dev: Option<usize>,
        build_fs: F,
        creds: &FsCreds,
    ) -> Result<(), isize>
    where
        F: FnOnce() -> Result<Arc<dyn Filesystem>, isize>,
    {
        self.mount_existing_with_read_only_as(cwd, target, backing_dev, false, build_fs, creds)
    }

    pub fn mount_existing_with_read_only<'a, F>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        backing_dev: Option<usize>,
        read_only: bool,
        build_fs: F,
    ) -> Result<(), isize>
    where
        F: FnOnce() -> Result<Arc<dyn Filesystem>, isize>,
    {
        self.mount_existing_with_read_only_as(
            cwd,
            target,
            backing_dev,
            read_only,
            build_fs,
            &FsCreds::root(),
        )
    }

    pub fn mount_existing_with_read_only_as<'a, F>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        backing_dev: Option<usize>,
        read_only: bool,
        build_fs: F,
        creds: &FsCreds,
    ) -> Result<(), isize>
    where
        F: FnOnce() -> Result<Arc<dyn Filesystem>, isize>,
    {
        self.mount_existing_with_flags_as(
            cwd,
            target,
            backing_dev,
            read_only,
            false,
            build_fs,
            creds,
        )
    }

    pub fn mount_existing_with_flags<'a, F>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        backing_dev: Option<usize>,
        read_only: bool,
        nosuid: bool,
        build_fs: F,
    ) -> Result<(), isize>
    where
        F: FnOnce() -> Result<Arc<dyn Filesystem>, isize>,
    {
        self.mount_existing_with_flags_as(
            cwd,
            target,
            backing_dev,
            read_only,
            nosuid,
            build_fs,
            &FsCreds::root(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mount_existing_with_flags_as<'a, F>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        backing_dev: Option<usize>,
        read_only: bool,
        nosuid: bool,
        build_fs: F,
        creds: &FsCreds,
    ) -> Result<(), isize>
    where
        F: FnOnce() -> Result<Arc<dyn Filesystem>, isize>,
    {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let target_node = self
            .resolve_existing(cwd, target, true, creds)
            .map_err(FsError::to_errno)?;
        if !self.ns.contains_mount(target_node.mount.id) {
            return Err(FsError::InvalidInput.to_errno());
        }
        if target_node.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory.to_errno());
        }
        let at_mount_root = target_node.meta.ino == target_node.mount.root_ino;
        if (at_mount_root
            && (target_node.mount.attachment == MountAttachment::Root || backing_dev.is_some()))
            || (!at_mount_root
                && self
                    .ns
                    .has_mount_in_subtree(&target_node.mount, target_node.meta)
                    .map_err(FsError::to_errno)?)
            || backing_dev.is_some_and(|dev| {
                self.ns
                    .core
                    .active_backing_devices
                    .lock()
                    .contains_key(&dev)
            })
        {
            return Err(FsError::Busy.to_errno());
        }
        let mount = Self::new_mount(
            &self.ns.core,
            &Arc::downgrade(&self.ns),
            build_fs()?,
            (
                MountAttachment::HostNode {
                    parent_mount_id: target_node.mount.id,
                    host_ino: target_node.meta.ino,
                },
                None,
            ),
            backing_dev,
            (read_only, nosuid),
            target_node.abs_path,
        );
        self.ns.mounts.write().push(mount);
        Ok(())
    }

    pub fn bind_mount<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        source: &str,
        target: &str,
        recursive: bool,
    ) -> Result<(), FsError> {
        self.bind_mount_as(cwd, source, target, recursive, &FsCreds::root())
    }

    pub fn bind_mount_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        source: &str,
        target: &str,
        recursive: bool,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let core = &self.ns.core;
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let src = self.resolve_existing(cwd, source, true, creds)?;
        let dst = self.resolve_existing(cwd, target, true, creds)?;
        if !self.ns.contains_mount(src.mount.id) || !self.ns.contains_mount(dst.mount.id) {
            return Err(FsError::InvalidInput);
        }
        let directory = src.meta.kind == NodeKind::Directory;
        if directory != (dst.meta.kind == NodeKind::Directory) {
            return Err(FsError::NotADirectory);
        }
        if dst.mount.attachment == MountAttachment::Root && dst.meta.ino == dst.mount.root_ino {
            return Err(FsError::InvalidInput);
        }
        let attachment_parent_ino = if directory { None } else { dst.parent_ino };

        // 挂载表按父挂载先于子挂载的顺序登记。先完成可能失败的检查，再发布整棵子树。
        let id = core.next_mount_id();
        let mut ids = BTreeMap::from([(src.mount.id, id)]);
        let mut children = Vec::new();
        if recursive && directory {
            let mounts = self.ns.mounts.read().clone();
            for child in mounts {
                let Some(parent_id) = child.attachment.parent_id() else {
                    continue;
                };
                if !ids.contains_key(&parent_id)
                    || (parent_id == src.mount.id
                        && !MountNamespace::attachment_in_subtree(&child, &src.mount, src.meta)?)
                {
                    continue;
                }
                ids.insert(child.id, core.next_mount_id());
                children.push(child);
            }
        }

        let mount = Mount {
            id,
            fs_key: src.mount.fs_key,
            fs: src.mount.fs.clone(),
            root_ino: src.meta.ino,
            root_kind: src.meta.kind,
            read_only: AtomicBool::new(src.mount.read_only.load(Ordering::Relaxed)),
            nosuid: AtomicBool::new(src.mount.is_nosuid()),
            writable_files: AtomicUsize::new(0),
            pins_root: true,
            backing_dev: None,
            attachment: MountAttachment::HostNode {
                parent_mount_id: dst.mount.id,
                host_ino: dst.meta.ino,
            },
            mount_point_hint: dst.abs_path.clone(),
            core: Arc::downgrade(core),
            namespace: Arc::downgrade(&self.ns),
            attachment_parent_ino,
            unmounted_explicitly: AtomicBool::new(false),
        }
        .register(core);
        let mut additions = Vec::with_capacity(1 + children.len());
        additions.push(mount);
        let source_depth = src.abs_path.trim_end_matches('/').matches('/').count();
        for child in children {
            // 以路径深度截取后缀，FAT 可用不同大小写或短文件名查到同一个目录。
            let suffix = child
                .mount_point_hint
                .match_indices('/')
                .nth(source_depth)
                .map_or("", |(start, _)| &child.mount_point_hint[start..]);
            let hint = format!("{}{suffix}", dst.abs_path);
            additions.push(child.clone_attached(core, &ids, &Arc::downgrade(&self.ns), hint, None));
        }
        self.ns.mounts.write().extend(additions);
        Ok(())
    }

    pub fn check_private_mount<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
    ) -> Result<(), FsError> {
        self.check_private_mount_as(cwd, target, &FsCreds::root())
    }

    pub fn check_private_mount_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, target, true, creds)?;
        if !self.ns.contains_mount(node.mount.id) {
            return Err(FsError::InvalidInput);
        }
        if node.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        if node.meta.ino != node.mount.root_ino {
            return Err(FsError::InvalidInput);
        }
        Ok(())
    }

    pub fn remount_mount_flags<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        read_only: bool,
    ) -> Result<(), FsError> {
        self.remount_mount_flags_as(cwd, target, read_only, &FsCreds::root())
    }

    pub fn remount_mount_flags_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        read_only: bool,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        self.remount_mount_flags_inner(cwd, target, read_only, None, false, creds)
    }

    pub fn remount_mount_flags_with_nosuid<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        read_only: bool,
        nosuid: bool,
    ) -> Result<(), FsError> {
        self.remount_mount_flags_with_nosuid_as(cwd, target, read_only, nosuid, &FsCreds::root())
    }

    pub fn remount_mount_flags_with_nosuid_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        read_only: bool,
        nosuid: bool,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        self.remount_mount_flags_inner(cwd, target, read_only, Some(nosuid), false, creds)
    }

    pub fn remount_mount_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        read_only: bool,
        nosuid: bool,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        self.remount_mount_flags_inner(cwd, target, read_only, Some(nosuid), true, creds)
    }

    fn remount_mount_flags_inner<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        read_only: bool,
        nosuid: Option<bool>,
        sync_on_ro: bool,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, target, true, creds)?;
        if !self.ns.contains_mount(node.mount.id) {
            return Err(FsError::InvalidInput);
        }
        if node.meta.ino != node.mount.root_ino {
            return Err(FsError::InvalidInput);
        }
        if !read_only && node.mount.fs.is_read_only() {
            return Err(FsError::ReadOnly);
        }
        let was_read_only = node.mount.effective_read_only();
        if read_only && !was_read_only {
            if node.mount.writable_files.load(Ordering::Relaxed) != 0 {
                return Err(FsError::Busy);
            }
            if sync_on_ro {
                node.mount.fs.sync()?;
            }
        }
        node.mount.read_only.store(read_only, Ordering::Relaxed);
        if let Some(nosuid) = nosuid {
            node.mount.nosuid.store(nosuid, Ordering::Relaxed);
        }
        Ok(())
    }

    /// 卸载当前可见的非根挂载点。
    pub fn umount(&self, mount_point: &str) -> Result<(), FsError> {
        let result = (|| {
            let _op = self.ns.core.op_lock.lock();
            if !mount_point.starts_with('/') {
                return Err(FsError::InvalidInput);
            }
            if mount_point.trim_end_matches('/').is_empty() {
                return Err(FsError::Busy);
            }
            let (parent, name) =
                self.resolve_parent_and_name("/", mount_point, &FsCreds::root())?;
            let mut node = parent;
            if let Some(mount) = self.ns.virtual_mount(node.mount.id, node.meta.ino, &name) {
                node.set_mount_root(mount)?;
            } else {
                node.meta = node
                    .mount
                    .fs
                    .lookup(node.meta.ino, &name)?
                    .ok_or(FsError::NotFound)?;
                if self.ns.host_mount(node.mount.id, node.meta.ino).is_none() {
                    return Err(FsError::NotFound);
                }
            }
            self.ns.enter_topmost_mount(&mut node)?;
            let id = node.mount.id;
            drop(node);
            self.umount_by_id(id)
        })();
        self.ns.core.drain_pending_autoclear();
        result
    }

    /// 用户态 `umount2`：目标路径不存在返回 `NotFound`，存在但非挂载点返回 `InvalidInput`。
    pub fn umount_existing<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        nofollow: bool,
    ) -> Result<(), FsError> {
        self.umount_existing_as(cwd, target, nofollow, &FsCreds::root())
    }

    pub fn umount_existing_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        nofollow: bool,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let result = (|| {
            let cwd = cwd.into();
            let _op = self.lock_paths([cwd]);
            let node = self.resolve_existing(cwd, target, !nofollow, creds)?;
            if !self.ns.contains_mount(node.mount.id) {
                return Err(FsError::InvalidInput);
            }
            if (nofollow && node.meta.kind == NodeKind::Symlink)
                || node.meta.ino != node.mount.root_ino
            {
                return Err(FsError::InvalidInput);
            }
            let id = node.mount.id;
            drop(node);
            self.umount_by_id(id)
        })();
        self.ns.core.drain_pending_autoclear();
        result
    }

    /// 关机前按逆序卸载全部非根挂载点，遇到错误时继续处理其他挂载并保留失败条目。
    pub fn umount_all_non_root(&self) -> Result<(), FsError> {
        self.umount_mounts_except(&[])
    }

    /// 按逆序卸载除 `keep` 列表及根挂载点之外的全部挂载点，供测试组间清理使用。
    pub fn umount_mounts_except(&self, keep: &[&str]) -> Result<(), FsError> {
        let result = (|| {
            let _op = self.ns.core.op_lock.lock();
            let mut kept_ids = BTreeSet::new();
            for path in keep {
                match self.resolve_existing("/", path, true, &FsCreds::root()) {
                    Ok(node) if node.meta.ino == node.mount.root_ino => {
                        let mut mount = node.mount;
                        kept_ids.insert(mount.id);
                        while let Some(id) = mount.attachment.parent_id() {
                            kept_ids.insert(id);
                            mount = self.ns.mount_by_id(id)?;
                        }
                    }
                    Ok(_) | Err(FsError::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
            let ids: Vec<_> = self
                .ns
                .mounts
                .read()
                .iter()
                .rev()
                .filter(|m| m.attachment != MountAttachment::Root && !kept_ids.contains(&m.id))
                .map(|m| m.id)
                .collect();
            let mut result = Ok(());
            for id in ids {
                if let Err(err) = self.umount_by_id(id) {
                    result = result.and(Err(err));
                }
            }
            if let Err(err) = self.ns.core.retry_pending_unmounts_locked() {
                result = result.and(Err(err));
            }
            result
        })();
        self.ns.core.drain_pending_autoclear();
        result
    }

    /// 在持有 `SharedVfsCore::op_lock` 下执行回调，保证挂载/打开计数查询与设备状态变更原子同步。
    /// 若回调需要释放可能重入 `op_lock` 的 `OpenFileDescription`，应将其作为返回值带出锁外 `drop`。
    pub fn with_op_lock<R>(&self, f: impl FnOnce() -> R) -> R {
        let _op = self.ns.core.op_lock.lock();
        f()
    }

    /// 查询底层块设备（由 `dev_key` 标识）是否仍被任意挂载点使用。
    pub fn is_backing_dev_mounted(&self, dev_key: usize) -> bool {
        self.ns
            .core
            .active_backing_devices
            .lock()
            .contains_key(&dev_key)
    }

    /// 查询指定 `(fs_key, ino)` 当前活跃打开文件描述计数。
    pub fn open_inode_count(&self, fs_key: usize, ino: u64) -> usize {
        self.ns
            .core
            .open_inodes
            .lock()
            .get(&(fs_key, ino))
            .map_or(0, |s| s.open_count)
    }

    /// 登记 `LO_FLAGS_AUTOCLEAR` 回环设备：在最后一个 fd 关闭且所有挂载点卸载后自动解绑。
    pub fn register_loop_autoclear(&self, fs_key: usize, ino: u64, dev: &Arc<LoopDevice>) {
        self.ns.core.register_loop_autoclear(fs_key, ino, dev);
    }

    /// 取消 `LO_FLAGS_AUTOCLEAR` 登记，避免表项滞留。
    pub fn unregister_loop_autoclear(&self, dev_key: usize) {
        self.ns.core.unregister_loop_autoclear(dev_key);
    }

    fn umount_by_id(&self, id: MountId) -> Result<(), FsError> {
        let core = &self.ns.core;
        let (pos, mount) = {
            let mounts = self.ns.mounts.read();
            let pos = mounts
                .iter()
                .position(|m| m.id == id)
                .ok_or(FsError::NotFound)?;
            let mount = &mounts[pos];
            if mount.attachment == MountAttachment::Root
                || Arc::strong_count(mount) > 1
                || mounts.iter().any(|m| m.attachment.parent_id() == Some(id))
            {
                return Err(FsError::Busy);
            }
            (pos, mount.clone())
        };

        let mut reaped_root = false;
        let result = if core.active_fs_mounts.lock().get(&mount.fs_key) == Some(&1) {
            core.reap_pending_locked(Some(mount.fs_key))?;
            let key = (mount.fs_key, mount.root_ino);
            let last_orphan_ref = mount.pins_root
                && core
                    .open_inodes
                    .lock()
                    .get(&key)
                    .is_some_and(|state| state.open_count == 1 && state.pending_reap);
            if last_orphan_ref {
                // Ext4 拒绝在尚有孤儿 inode 时卸载。此处仅剩绑定根本身持有引用。
                mount.fs.reap_unlinked(mount.root_ino)?;
                core.open_inodes.lock().remove(&key);
                reaped_root = true;
            }
            mount.fs.unmount()
        } else {
            mount.fs.sync()
        };
        if !reaped_root {
            result?;
            mount.release_root(core);
        } else if result.is_err() {
            // 根 inode 已回收但后端卸载失败：保留底层设备占用并登记待重试卸载，避免 Drop 提前触发 AUTOCLEAR。
            core.pending_unmounts
                .lock()
                .insert(mount.fs_key, mount.fs.clone());
        }
        // 若根 inode 已回收，即使最后的后端卸载报错也不能保留失效的挂载点。
        self.ns.mounts.write().remove(pos);
        mount.unmounted_explicitly.store(true, Ordering::Relaxed);
        result
    }

    /// 格式化当前挂载表，供 `/proc/mounts` 使用。
    pub fn mounts_text(&self) -> String {
        let mounts = self.ns.mounts.read();
        let mut out = String::new();
        for m in mounts.iter() {
            let fs_name = m.fs.name();
            let opts = if m.effective_read_only() { "ro" } else { "rw" };
            let nosuid = if m.is_nosuid() { ",nosuid" } else { "" };
            out.push_str(&format!(
                "{fs_name} {} {fs_name} {opts}{nosuid} 0 0\n",
                m.mount_point_hint
            ));
        }
        out
    }

    /// 打开文件或目录，返回可供 `FdTable` 安装的 `Arc<OpenFileDescription>`。
    pub fn open<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        flags: OpenFlags,
        mode: u16,
    ) -> Result<Arc<OpenFileDescription>, FsError> {
        self.open_as(cwd, path, flags, mode, &FsCreds::root())
    }

    pub fn open_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        flags: OpenFlags,
        mode: u16,
        creds: &FsCreds,
    ) -> Result<Arc<OpenFileDescription>, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let path_only = flags.contains(OpenFlags::PATH);
        let requested_creat = !path_only && flags.contains(OpenFlags::CREAT);
        let flags = if path_only {
            flags & (OpenFlags::PATH | OpenFlags::DIRECTORY | OpenFlags::NOFOLLOW)
        } else {
            flags
        };
        let creat_excl = flags.contains(OpenFlags::CREAT | OpenFlags::EXCL);
        let follow_last = !flags.contains(OpenFlags::NOFOLLOW) && !creat_excl;

        let (resolved, created) = match self.walk_path(cwd, path, follow_last, creds)? {
            WalkOutcome::Found(node) => {
                if creat_excl {
                    return Err(FsError::AlreadyExists);
                }
                if !path_only && node.meta.kind == NodeKind::Symlink {
                    return Err(FsError::TooManySymlinks);
                }
                // fs.protected_regular=1 也适用于 root 和只读 O_CREAT。
                if requested_creat
                    && node.meta.kind == NodeKind::RegularFile
                    && let Some(parent) = node.parent_meta
                    && parent.mode & 0o1002 == 0o1002
                    && node.meta.uid != parent.uid
                    && node.meta.uid != creds.uid
                {
                    return Err(FsError::PermissionDenied);
                }
                (node, false)
            }
            WalkOutcome::MissingLeaf {
                parent,
                name,
                trailing_slash,
            } => {
                if !flags.contains(OpenFlags::CREAT) {
                    return Err(FsError::NotFound);
                }
                if flags.contains(OpenFlags::DIRECTORY) {
                    return Err(FsError::InvalidInput);
                }
                if trailing_slash {
                    return Err(FsError::IsADirectory);
                }
                parent.mount.check_writable()?;
                creds.check_access(&parent.meta, MAY_WRITE | MAY_EXEC)?;
                let mut child_mode = mode & 0o7777;
                let child_gid = if parent.meta.mode & 0o2000 != 0 {
                    if creds.uid != 0 && !creds.in_group(parent.meta.gid) {
                        child_mode &= !0o2000;
                    }
                    parent.meta.gid
                } else {
                    creds.gid
                };
                let meta = parent
                    .mount
                    .fs
                    .create_file(parent.meta.ino, &name, child_mode)?;
                let meta = init_child_owner(&parent.mount, meta, creds.uid, child_gid)?;
                (
                    ResolvedNode {
                        mount: parent.mount,
                        meta,
                        parent_ino: Some(parent.meta.ino),
                        parent_meta: Some(parent.meta),
                        abs_path: child_abs_path(&parent.abs_path, &name),
                    },
                    true,
                )
            }
        };

        if flags.contains(OpenFlags::DIRECTORY) && resolved.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        let writable = flags.contains(OpenFlags::WRONLY) || flags.contains(OpenFlags::RDWR);
        if resolved.meta.kind == NodeKind::Directory && writable {
            return Err(FsError::IsADirectory);
        }
        if (writable || flags.contains(OpenFlags::TRUNC))
            && resolved.meta.kind.writes_filesystem_data()
        {
            resolved.mount.check_writable()?;
        }
        if writable
            && resolved.meta.kind == NodeKind::BlockDevice
            && resolved
                .mount
                .fs
                .block_device(resolved.meta.ino)
                .is_some_and(|d| d.read_only())
        {
            return Err(FsError::ReadOnly);
        }
        if !path_only && !created {
            let mut mask = if flags.contains(OpenFlags::RDWR) {
                MAY_READ | MAY_WRITE
            } else if flags.contains(OpenFlags::WRONLY) {
                MAY_WRITE
            } else {
                MAY_READ
            };
            if flags.contains(OpenFlags::TRUNC) {
                mask |= MAY_WRITE;
            }
            creds.check_access(&resolved.meta, mask)?;
        }
        if !path_only {
            resolved.mount.fs.on_open(resolved.meta.ino, flags)?;
        }
        if flags.contains(OpenFlags::TRUNC)
            && writable
            && resolved.meta.kind == NodeKind::RegularFile
        {
            resolved.mount.fs.truncate(resolved.meta.ino, 0)?;
            if !created {
                resolved.mount.clear_suid_sgid_if_unprivileged(
                    resolved.meta.ino,
                    resolved.meta.kind,
                    creds,
                )?;
            }
        }

        Ok(self.finish_open(resolved, flags))
    }

    pub fn open_exec_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        creds: &FsCreds,
    ) -> Result<Arc<OpenFileDescription>, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, path, true, creds)?;
        if node.meta.kind != NodeKind::RegularFile {
            return Err(FsError::PermissionDenied);
        }
        creds.check_access(&node.meta, MAY_EXEC)?;
        Ok(self.finish_open(node, OpenFlags::RDONLY))
    }

    fn finish_open(&self, resolved: ResolvedNode, flags: OpenFlags) -> Arc<OpenFileDescription> {
        self.ns
            .core
            .acquire_open_inode(resolved.mount.fs_key, resolved.meta.ino);
        Arc::new(OpenFileDescription::new(
            resolved.mount,
            resolved.meta.ino,
            resolved.meta.kind,
            flags,
            resolved.abs_path,
            &self.ns.core,
        ))
    }

    pub fn canonical<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
    ) -> Result<String, FsError> {
        self.canonical_as(cwd, path, &FsCreds::root())
    }

    pub fn canonical_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        creds: &FsCreds,
    ) -> Result<String, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        Ok(self.resolve_existing(cwd, path, true, creds)?.abs_path)
    }

    pub fn read_only(&self, path: &str) -> Result<bool, FsError> {
        self.read_only_with_follow(PathBase::Root, path, true)
    }

    pub fn read_only_with_follow<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
    ) -> Result<bool, FsError> {
        self.read_only_with_follow_as(cwd, path, follow, &FsCreds::root())
    }

    pub fn read_only_with_follow_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
        creds: &FsCreds,
    ) -> Result<bool, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        Ok(self
            .resolve_existing(cwd, path, follow, creds)?
            .mount
            .effective_read_only())
    }

    pub fn io_sectors(&self) -> (u64, u64) {
        let mounts = self.ns.mounts.read();
        let (mut read, mut written) = (0u64, 0u64);
        for (i, mount) in mounts.iter().enumerate() {
            if !mounts[..i].iter().any(|other| other.fs_key == mount.fs_key) {
                let (r, w) = mount.fs.io_sectors();
                read = read.saturating_add(r);
                written = written.saturating_add(w);
            }
        }
        (read, written)
    }

    pub fn stats<'a>(&self, cwd: impl Into<PathBase<'a>>, path: &str) -> Result<FsStats, FsError> {
        self.stats_as(cwd, path, &FsCreds::root())
    }

    pub fn stats_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        creds: &FsCreds,
    ) -> Result<FsStats, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        self.resolve_existing(cwd, path, true, creds)?.mount.stats()
    }

    pub fn set_times<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
        times: [FileTime; 2],
    ) -> Result<(), FsError> {
        self.set_times_as(cwd, path, follow, times, &FsCreds::root())
    }

    pub fn set_times_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
        times: [FileTime; 2],
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, path, follow, creds)?;
        node.mount.set_times_as(node.meta.ino, times, creds)
    }

    pub fn set_mode<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
        mode: u16,
    ) -> Result<(), FsError> {
        self.set_mode_as(cwd, path, follow, mode, &FsCreds::root())
    }

    pub fn set_mode_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
        mode: u16,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, path, follow, creds)?;
        node.mount.check_writable()?;
        if node.meta.kind == NodeKind::Symlink {
            return Err(FsError::Unsupported);
        }
        node.mount.fs.set_mode(node.meta.ino, mode & 0o7777)
    }

    pub fn set_owner<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Result<(), FsError> {
        self.set_owner_as(cwd, path, follow, uid, gid, &FsCreds::root())
    }

    pub fn set_owner_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
        uid: Option<u32>,
        gid: Option<u32>,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, path, follow, creds)?;
        node.mount.check_writable()?;
        node.mount.fs.set_owner_as(node.meta.ino, uid, gid, creds)
    }

    pub fn init_owner<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
        uid: u32,
        gid: u32,
    ) -> Result<(), FsError> {
        self.init_owner_as(cwd, path, follow, uid, gid, &FsCreds::root())
    }

    pub fn init_owner_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow: bool,
        uid: u32,
        gid: u32,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, path, follow, creds)?;
        node.mount.check_writable()?;
        node.mount.fs.init_owner(node.meta.ino, uid, gid)
    }

    pub fn stat<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow_last: bool,
    ) -> Result<Metadata, FsError> {
        self.stat_as(cwd, path, follow_last, &FsCreds::root())
    }

    pub fn stat_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow_last: bool,
        creds: &FsCreds,
    ) -> Result<Metadata, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        Ok(self.resolve_existing(cwd, path, follow_last, creds)?.meta)
    }

    pub fn read_dir<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
    ) -> Result<Vec<DirEntry>, FsError> {
        self.read_dir_as(cwd, path, &FsCreds::root())
    }

    pub fn read_dir_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        creds: &FsCreds,
    ) -> Result<Vec<DirEntry>, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, path, true, creds)?;
        if node.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        creds.check_access(&node.meta, MAY_READ)?;
        let mut entries = node.mount.fs.read_dir(node.meta.ino)?;
        if let Some(ns) = node.mount.active_namespace() {
            ns.augment_dir_with_mounts(&node.mount, node.meta.ino, &mut entries);
        }
        Ok(entries)
    }

    pub fn mknod_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        kind: NodeKind,
        mode: u16,
        creds: &FsCreds,
    ) -> Result<Metadata, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let (parent, name) = self.vacant_entry_as(cwd, path, false, creds)?;
        parent.mount.check_writable()?;
        creds.check_access(&parent.meta, MAY_WRITE | MAY_EXEC)?;
        if matches!(kind, NodeKind::CharDevice | NodeKind::BlockDevice) && creds.uid != 0 {
            return Err(FsError::NotPermitted);
        }
        let (child_gid, mut child_mode) = if parent.meta.mode & 0o2000 != 0 {
            (parent.meta.gid, mode & 0o7777)
        } else {
            (creds.gid, mode & 0o7777)
        };
        if child_mode & 0o2000 != 0 && !creds.in_group(child_gid) && creds.uid != 0 {
            child_mode &= !0o2000;
        }
        let meta = if kind == NodeKind::RegularFile {
            parent
                .mount
                .fs
                .create_file(parent.meta.ino, &name, child_mode)?
        } else {
            parent
                .mount
                .fs
                .create_special(parent.meta.ino, &name, kind, child_mode)?
        };
        init_child_owner(&parent.mount, meta, creds.uid, child_gid)
    }

    pub fn mkdir<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        mode: u16,
    ) -> Result<Metadata, FsError> {
        self.mkdir_as(cwd, path, mode, &FsCreds::root())
    }

    pub fn mkdir_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        mode: u16,
        creds: &FsCreds,
    ) -> Result<Metadata, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let (parent, name) = self.vacant_entry_as(cwd, path, true, creds)?;
        parent.mount.check_writable()?;
        creds.check_access(&parent.meta, MAY_WRITE | MAY_EXEC)?;
        let (child_gid, child_mode) = if parent.meta.mode & 0o2000 != 0 {
            (parent.meta.gid, (mode & 0o7777) | 0o2000)
        } else {
            (creds.gid, mode & 0o7777)
        };
        let meta = parent
            .mount
            .fs
            .create_dir(parent.meta.ino, &name, child_mode)?;
        init_child_owner(&parent.mount, meta, creds.uid, child_gid)
    }

    pub fn symlink<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        linkpath: &str,
    ) -> Result<Metadata, FsError> {
        self.symlink_as(cwd, target, linkpath, &FsCreds::root())
    }

    pub fn symlink_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        target: &str,
        linkpath: &str,
        creds: &FsCreds,
    ) -> Result<Metadata, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        if target.is_empty() {
            return Err(FsError::NotFound);
        }
        let (parent, name) = self.vacant_entry_as(cwd, linkpath, false, creds)?;
        parent.mount.check_writable()?;
        creds.check_access(&parent.meta, MAY_WRITE | MAY_EXEC)?;
        let child_gid = if parent.meta.mode & 0o2000 != 0 {
            parent.meta.gid
        } else {
            creds.gid
        };
        let meta = parent
            .mount
            .fs
            .create_symlink(parent.meta.ino, &name, target)?;
        init_child_owner(&parent.mount, meta, creds.uid, child_gid)
    }

    pub fn readlink<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
    ) -> Result<String, FsError> {
        self.readlink_as(cwd, path, &FsCreds::root())
    }

    pub fn readlink_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        creds: &FsCreds,
    ) -> Result<String, FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let node = self.resolve_existing(cwd, path, false, creds)?;
        if node.meta.kind != NodeKind::Symlink {
            return Err(FsError::InvalidInput);
        }
        node.mount.fs.read_symlink(node.meta.ino)
    }

    pub fn hard_link<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        oldpath: &str,
        newpath: &str,
    ) -> Result<Metadata, FsError> {
        self.hard_link_as(cwd, oldpath, newpath, &FsCreds::root())
    }

    pub fn hard_link_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        oldpath: &str,
        newpath: &str,
        creds: &FsCreds,
    ) -> Result<Metadata, FsError> {
        self.link_at_as(cwd, oldpath, newpath, false, creds)
    }

    pub fn link_at<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        oldpath: &str,
        newpath: &str,
        follow_source: bool,
    ) -> Result<Metadata, FsError> {
        self.link_at_as(cwd, oldpath, newpath, follow_source, &FsCreds::root())
    }

    pub fn link_at_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        oldpath: &str,
        newpath: &str,
        follow_source: bool,
        creds: &FsCreds,
    ) -> Result<Metadata, FsError> {
        let cwd = cwd.into();
        self.link_at_bases_as(cwd, oldpath, cwd, newpath, follow_source, creds)
    }

    pub fn link_at_bases<'a, 'b>(
        &self,
        old_base: impl Into<PathBase<'a>>,
        target: &str,
        new_base: impl Into<PathBase<'b>>,
        link_path: &str,
        follow_target: bool,
    ) -> Result<Metadata, FsError> {
        self.link_at_bases_as(
            old_base,
            target,
            new_base,
            link_path,
            follow_target,
            &FsCreds::root(),
        )
    }

    pub fn link_at_bases_as<'a, 'b>(
        &self,
        old_base: impl Into<PathBase<'a>>,
        target: &str,
        new_base: impl Into<PathBase<'b>>,
        link_path: &str,
        follow_target: bool,
        creds: &FsCreds,
    ) -> Result<Metadata, FsError> {
        let old_base = old_base.into();
        let new_base = new_base.into();
        let _op = self.lock_paths([old_base, new_base]);
        let target = self.resolve_existing(old_base, target, follow_target, creds)?;
        let (new_parent, new_name) = self.vacant_entry_as(new_base, link_path, false, creds)?;
        if target.mount.id != new_parent.mount.id {
            return Err(FsError::CrossDevice);
        }
        new_parent.mount.check_writable()?;
        creds.check_access(&new_parent.meta, MAY_WRITE | MAY_EXEC)?;
        new_parent
            .mount
            .fs
            .hard_link(target.meta.ino, new_parent.meta.ino, &new_name)
    }

    pub fn unlink<'a>(&self, cwd: impl Into<PathBase<'a>>, path: &str) -> Result<(), FsError> {
        self.unlink_as(cwd, path, &FsCreds::root())
    }

    pub fn unlink_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        if path.ends_with('/') {
            let trimmed = path.trim_end_matches('/');
            if trimmed.is_empty() {
                return Err(FsError::IsADirectory);
            }
            let target = self.resolve_existing(cwd, trimmed, true, creds)?;
            return if target.meta.ino == target.mount.root_ino
                && target.mount.attachment != MountAttachment::Root
                && target.mount.active_namespace().is_some()
            {
                Err(FsError::Busy)
            } else if target.meta.kind == NodeKind::Directory {
                Err(FsError::IsADirectory)
            } else {
                Err(FsError::NotADirectory)
            };
        }
        let (parent, name) = self.resolve_parent_and_name(cwd, path, creds)?;
        if let Some(ns) = parent.mount.active_namespace()
            && (ns
                .virtual_mount(parent.mount.id, parent.meta.ino, &name)
                .is_some()
                || parent
                    .mount
                    .fs
                    .lookup(parent.meta.ino, &name)?
                    .is_some_and(|target| ns.host_mount(parent.mount.id, target.ino).is_some()))
        {
            return Err(FsError::Busy);
        }
        parent.mount.check_writable()?;
        creds.check_access(&parent.meta, MAY_WRITE | MAY_EXEC)?;
        if let Some(victim) = parent.mount.fs.lookup(parent.meta.ino, &name)? {
            check_sticky(&parent.meta, &victim, creds)?;
        }
        let (ino, requires_reap) = parent.mount.fs.unlink(parent.meta.ino, &name)?;
        self.ns.core.handle_unlinked_inode(
            parent.mount.fs_key,
            ino,
            requires_reap,
            &parent.mount.fs,
        )
    }

    pub fn rmdir<'a>(&self, cwd: impl Into<PathBase<'a>>, path: &str) -> Result<(), FsError> {
        self.rmdir_as(cwd, path, &FsCreds::root())
    }

    pub fn rmdir_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let cwd = cwd.into();
        let _op = self.lock_paths([cwd]);
        let (parent, name) = self.resolve_parent_and_name(cwd, path, creds)?;
        if let Some(ns) = parent.mount.active_namespace()
            && (ns
                .virtual_mount(parent.mount.id, parent.meta.ino, &name)
                .is_some()
                || if let Some(target) = parent.mount.fs.lookup(parent.meta.ino, &name)? {
                    ns.has_mount_in_subtree(&parent.mount, target)?
                } else {
                    false
                })
        {
            return Err(FsError::Busy);
        }
        parent.mount.check_writable()?;
        creds.check_access(&parent.meta, MAY_WRITE | MAY_EXEC)?;
        if let Some(victim) = parent.mount.fs.lookup(parent.meta.ino, &name)? {
            check_sticky(&parent.meta, &victim, creds)?;
        }
        let (ino, requires_reap) = parent.mount.fs.rmdir(parent.meta.ino, &name)?;
        self.ns.core.handle_unlinked_inode(
            parent.mount.fs_key,
            ino,
            requires_reap,
            &parent.mount.fs,
        )
    }

    pub fn rename<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        oldpath: &str,
        newpath: &str,
    ) -> Result<(), FsError> {
        self.rename_as(cwd, oldpath, newpath, &FsCreds::root())
    }

    pub fn rename_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        oldpath: &str,
        newpath: &str,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        self.rename_with_flags_as(cwd, oldpath, newpath, false, creds)
    }

    pub fn rename_with_flags<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        oldpath: &str,
        newpath: &str,
        noreplace: bool,
    ) -> Result<(), FsError> {
        self.rename_with_flags_as(cwd, oldpath, newpath, noreplace, &FsCreds::root())
    }

    pub fn rename_with_flags_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        oldpath: &str,
        newpath: &str,
        noreplace: bool,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let cwd = cwd.into();
        self.rename_at_as(cwd, oldpath, cwd, newpath, noreplace, creds)
    }

    pub fn rename_at<'a, 'b>(
        &self,
        old_base: impl Into<PathBase<'a>>,
        oldpath: &str,
        new_base: impl Into<PathBase<'b>>,
        newpath: &str,
        noreplace: bool,
    ) -> Result<(), FsError> {
        self.rename_at_as(
            old_base,
            oldpath,
            new_base,
            newpath,
            noreplace,
            &FsCreds::root(),
        )
    }

    pub fn rename_at_as<'a, 'b>(
        &self,
        old_base: impl Into<PathBase<'a>>,
        oldpath: &str,
        new_base: impl Into<PathBase<'b>>,
        newpath: &str,
        noreplace: bool,
        creds: &FsCreds,
    ) -> Result<(), FsError> {
        let old_base = old_base.into();
        let new_base = new_base.into();
        let _op = self.lock_paths([old_base, new_base]);
        let (old_parent, old_name) = self.resolve_parent_and_name(old_base, oldpath, creds)?;
        let (new_parent, new_name) = self.resolve_parent_and_name(new_base, newpath, creds)?;
        let old_ns = old_parent.mount.active_namespace();
        let new_ns = new_parent.mount.active_namespace();
        if old_ns.as_ref().is_some_and(|ns| {
            ns.virtual_mount(old_parent.mount.id, old_parent.meta.ino, &old_name)
                .is_some()
        }) || new_ns.as_ref().is_some_and(|ns| {
            ns.virtual_mount(new_parent.mount.id, new_parent.meta.ino, &new_name)
                .is_some()
        }) {
            return Err(FsError::Busy);
        }
        let old_meta = old_parent
            .mount
            .fs
            .lookup(old_parent.meta.ino, &old_name)?
            .ok_or(FsError::NotFound)?;
        let new_meta = new_parent.mount.fs.lookup(new_parent.meta.ino, &new_name)?;
        if (if let Some(ns) = old_ns {
            ns.has_mount_in_subtree(&old_parent.mount, old_meta)?
        } else {
            false
        }) || (if let (Some(ns), Some(meta)) = (new_ns, new_meta) {
            ns.has_mount_in_subtree(&new_parent.mount, meta)?
        } else {
            false
        }) {
            return Err(FsError::Busy);
        }
        if old_parent.mount.id != new_parent.mount.id {
            return Err(FsError::CrossDevice);
        }
        if oldpath.ends_with('/') && old_meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        if newpath.ends_with('/') {
            if old_meta.kind != NodeKind::Directory {
                return Err(FsError::NotADirectory);
            }
            if let Some(ref meta) = new_meta
                && meta.kind != NodeKind::Directory
            {
                return Err(FsError::NotADirectory);
            }
        }
        if noreplace && new_meta.is_some() {
            return Err(FsError::AlreadyExists);
        }
        old_parent.mount.check_writable()?;
        new_parent.mount.check_writable()?;
        creds.check_access(&old_parent.meta, MAY_WRITE | MAY_EXEC)?;
        creds.check_access(&new_parent.meta, MAY_WRITE | MAY_EXEC)?;
        check_sticky(&old_parent.meta, &old_meta, creds)?;
        if let Some(ref victim) = new_meta {
            check_sticky(&new_parent.meta, victim, creds)?;
        }
        if old_meta.kind == NodeKind::Directory && old_parent.meta.ino != new_parent.meta.ino {
            creds.check_access(&old_meta, MAY_WRITE)?;
        }
        let replaced = old_parent.mount.fs.rename(
            old_parent.meta.ino,
            &old_name,
            new_parent.meta.ino,
            &new_name,
        )?;
        if let Some((ino, requires_reap)) = replaced {
            self.ns.core.handle_unlinked_inode(
                old_parent.mount.fs_key,
                ino,
                requires_reap,
                &old_parent.mount.fs,
            )?;
        }
        Ok(())
    }

    /// 重试所有延迟回收失败的孤儿 inode，并同步所有已挂载文件系统（按实例去重）。
    pub fn sync_all(&self) -> Result<(), FsError> {
        let result = (|| {
            let _op = self.ns.core.op_lock.lock();
            let mut first_err = self.ns.core.reap_pending_locked(None).err();
            if let Err(err) = self.ns.core.retry_pending_unmounts_locked()
                && first_err.is_none()
            {
                first_err = Some(err);
            }
            if let Some(err) = first_err {
                return Err(err);
            }
            let mut seen: Vec<FsKey> = Vec::new();
            let filesystems: Vec<Arc<dyn Filesystem>> = {
                let mounts = self.ns.mounts.read();
                mounts
                    .iter()
                    .filter_map(|m| {
                        if seen.contains(&m.fs_key) {
                            None
                        } else {
                            seen.push(m.fs_key);
                            Some(m.fs.clone())
                        }
                    })
                    .collect()
            };
            for fs in filesystems {
                fs.sync()?;
            }
            Ok(())
        })();
        self.ns.core.drain_pending_autoclear();
        result
    }

    fn root_node(&self) -> Result<ResolvedNode, FsError> {
        let mount = self.ns.mounts.read()[0].clone();
        let meta = mount.fs.stat(mount.root_ino)?;
        let mut root = ResolvedNode {
            mount,
            meta,
            parent_ino: None,
            parent_meta: None,
            abs_path: "/".into(),
        };
        self.ns.enter_topmost_mount(&mut root)?;
        Ok(root)
    }

    fn step_dotdot(&self, cur: &mut ResolvedNode) -> Result<(), FsError> {
        cur.parent_ino = None;
        cur.parent_meta = None;
        while cur.meta.ino == cur.mount.root_ino {
            let Some(ns) = cur.mount.active_namespace() else {
                return Ok(());
            };
            match cur.mount.attachment {
                MountAttachment::Root => return Ok(()),
                MountAttachment::HostNode {
                    parent_mount_id,
                    host_ino,
                } => {
                    cur.mount = ns.mount_by_id(parent_mount_id)?;
                    cur.meta = cur.mount.fs.stat(host_ino)?;
                }
                MountAttachment::VirtualChild {
                    parent_mount_id, ..
                } => {
                    let parent_ino = cur.mount.attachment_parent_ino;
                    cur.mount = ns.mount_by_id(parent_mount_id)?;
                    cur.meta = cur
                        .mount
                        .fs
                        .stat(parent_ino.unwrap_or(cur.mount.root_ino))?;
                    cur.pop_path_hint();
                    return Ok(());
                }
            }
        }
        cur.meta = cur
            .mount
            .fs
            .lookup(cur.meta.ino, "..")?
            .ok_or(FsError::NotFound)?;
        cur.pop_path_hint();
        Ok(())
    }

    fn resolve_existing<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        follow_last: bool,
        creds: &FsCreds,
    ) -> Result<ResolvedNode, FsError> {
        match self.walk_path(cwd.into(), path, follow_last, creds)? {
            WalkOutcome::Found(node) => Ok(node),
            WalkOutcome::MissingLeaf { .. } => Err(FsError::NotFound),
        }
    }

    /// 逐组件解析路径：先展开符号链接再处理 `..`，保留末尾 `/` 的目录约束，并支持跨挂载点回退与悬空链接末级创建定位。
    fn walk_path(
        &self,
        base: PathBase<'_>,
        path: &str,
        follow_last: bool,
        creds: &FsCreds,
    ) -> Result<WalkOutcome, FsError> {
        if path.is_empty() {
            return Err(FsError::NotFound);
        }
        let mut trailing_slash = path.len() > 1 && path.ends_with('/');
        let mut effective_follow_last = follow_last || trailing_slash;

        let mut queue: VecDeque<String> = VecDeque::new();
        let mut cur = match (path.starts_with('/'), base) {
            (true, _) | (_, PathBase::Root) => self.root_node()?,
            (_, PathBase::Path(cwd)) => {
                queue.extend(
                    cwd.split('/')
                        .filter(|comp| !comp.is_empty())
                        .map(ToString::to_string),
                );
                self.root_node()?
            }
            (_, PathBase::Dir(dir)) => {
                if dir.kind() != NodeKind::Directory {
                    return Err(FsError::NotADirectory);
                }
                if !Arc::ptr_eq(&dir.core, &self.ns.core) {
                    return Err(FsError::InvalidInput);
                }
                ResolvedNode {
                    mount: dir.mount.clone(),
                    meta: dir.stat()?,
                    parent_ino: None,
                    parent_meta: None,
                    abs_path: dir.path_hint_in(&self.ns),
                }
            }
        };
        queue.extend(
            path.split('/')
                .filter(|comp| !comp.is_empty())
                .map(ToString::to_string),
        );
        let mut symlink_depth = 0usize;

        while let Some(comp) = queue.pop_front() {
            let is_last = queue.is_empty();
            if cur.meta.kind != NodeKind::Directory {
                return Err(FsError::NotADirectory);
            }
            creds.check_access(&cur.meta, MAY_EXEC)?;
            if comp == "." {
                continue;
            }
            if comp == ".." {
                self.step_dotdot(&mut cur)?;
                continue;
            }

            let candidate_abs = child_abs_path(&cur.abs_path, &comp);
            let ns = cur.mount.active_namespace();
            if let Some(ns) = &ns
                && let Some(mount) = ns.virtual_mount(cur.mount.id, cur.meta.ino, &comp)
            {
                cur.set_mount_root(mount)?;
                ns.enter_topmost_mount(&mut cur)?;
                cur.abs_path = candidate_abs;
                continue;
            }

            match cur.mount.fs.lookup(cur.meta.ino, &comp)? {
                None => {
                    if is_last {
                        return Ok(WalkOutcome::MissingLeaf {
                            parent: cur,
                            name: comp,
                            trailing_slash,
                        });
                    }
                    return Err(FsError::NotFound);
                }
                Some(next_meta) => {
                    if next_meta.kind == NodeKind::Symlink && (!is_last || effective_follow_last) {
                        symlink_depth += 1;
                        if symlink_depth > MAX_SYMLINK_DEPTH {
                            return Err(FsError::TooManySymlinks);
                        }
                        if let Some(magic) = cur.mount.fs.magic_link_target(next_meta.ino)? {
                            match magic {
                                MagicLinkTarget::VfsNode(desc) => {
                                    let target_meta = desc.stat()?;
                                    if is_last
                                        && trailing_slash
                                        && target_meta.kind != NodeKind::Directory
                                    {
                                        return Err(FsError::NotADirectory);
                                    }
                                    cur = ResolvedNode {
                                        mount: desc.mount.clone(),
                                        meta: target_meta,
                                        parent_ino: None,
                                        parent_meta: None,
                                        abs_path: desc.path_hint_in(&self.ns),
                                    };
                                    continue;
                                }
                                MagicLinkTarget::NonVfsFd(pid, fd) => {
                                    if !is_last || trailing_slash {
                                        return Err(FsError::NotADirectory);
                                    }
                                    return Err(FsError::ExternalFd(pid, fd));
                                }
                            }
                        }
                        let target = cur.mount.fs.read_symlink(next_meta.ino)?;
                        if target.is_empty() {
                            return Err(FsError::NotFound);
                        }
                        if is_last && target.ends_with('/') {
                            trailing_slash = true;
                            effective_follow_last = true;
                        }
                        if target.starts_with('/') {
                            cur = self.root_node()?;
                        }
                        let target_parts: Vec<String> = target
                            .split('/')
                            .filter(|c| !c.is_empty())
                            .map(ToString::to_string)
                            .collect();
                        for part in target_parts.into_iter().rev() {
                            queue.push_front(part);
                        }
                    } else {
                        cur.parent_ino = Some(cur.meta.ino);
                        cur.parent_meta = Some(cur.meta);
                        cur.meta = next_meta;
                        if let Some(ns) = ns {
                            ns.enter_topmost_mount(&mut cur)?;
                        }
                        cur.abs_path = candidate_abs;
                    }
                }
            }
        }

        if trailing_slash && cur.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }

        Ok(WalkOutcome::Found(cur))
    }

    /// 创建目录项时，已存在的末级链接占用该名字。只有 mkdir 能在尾斜杠下创建新名字。
    fn vacant_entry_as<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        directory: bool,
        creds: &FsCreds,
    ) -> Result<(ResolvedNode, String), FsError> {
        let trimmed = path.trim_end_matches('/');
        let lookup = if trimmed.is_empty() { path } else { trimmed };
        match self.walk_path(cwd.into(), lookup, false, creds)? {
            WalkOutcome::Found(_) => Err(FsError::AlreadyExists),
            WalkOutcome::MissingLeaf { .. } if !directory && path.ends_with('/') => {
                Err(FsError::NotFound)
            }
            WalkOutcome::MissingLeaf { parent, name, .. } => Ok((parent, name)),
        }
    }

    /// 逐组件解析父目录（展开父路径中的所有符号链接后再处理 `..`），返回 `(父目录节点, 末级名)`。
    fn resolve_parent_and_name<'a>(
        &self,
        cwd: impl Into<PathBase<'a>>,
        path: &str,
        creds: &FsCreds,
    ) -> Result<(ResolvedNode, String), FsError> {
        if path.is_empty() {
            return Err(FsError::NotFound);
        }
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            return Err(FsError::InvalidInput);
        }
        let (parent_spec, name) = match trimmed.rsplit_once('/') {
            Some(("", n)) => ("/", n),
            Some((p, n)) => (p, n),
            None => (".", trimmed),
        };
        if name.is_empty() || name == "." || name == ".." {
            return Err(FsError::InvalidInput);
        }
        let parent = self.resolve_existing(cwd, parent_spec, true, creds)?;
        if parent.meta.kind != NodeKind::Directory {
            return Err(FsError::NotADirectory);
        }
        Ok((parent, name.to_string()))
    }
}

fn init_child_owner(
    mount: &Mount,
    meta: Metadata,
    uid: u32,
    gid: u32,
) -> Result<Metadata, FsError> {
    if uid == 0 && gid == 0 {
        return Ok(meta);
    }
    // FAT32 等后端不提供每个 inode 的属主。
    let _ = mount.fs.init_owner(meta.ino, uid, gid);
    mount.fs.stat(meta.ino)
}

fn check_sticky(parent: &Metadata, victim: &Metadata, creds: &FsCreds) -> Result<(), FsError> {
    if parent.mode & 0o1000 != 0
        && creds.uid != 0
        && creds.uid != parent.uid
        && creds.uid != victim.uid
    {
        Err(FsError::NotPermitted)
    } else {
        Ok(())
    }
}

fn child_abs_path(parent_abs: &str, name: &str) -> String {
    if parent_abs == "/" {
        format!("/{name}")
    } else {
        format!("{parent_abs}/{name}")
    }
}

#[cfg(test)]
mod tests;

#[test]
fn umount_mounts_except_keeps_system_mounts() {
    let clock = FsClock::new(|| (0, 0));
    let tmpfs = |dev| Arc::new(TmpFs::with_clock(dev, clock));
    let vfs = Vfs::new(tmpfs(1));
    let keep = ["/", "/dev", "/proc", "/tmp", "/dev/shm"];
    let user_mounts = ["/tmp/user", "/tmp/user/nested", "/extra"];
    for (i, path) in keep[1..].iter().chain(&user_mounts).enumerate() {
        vfs.mount(path, tmpfs(i as u64 + 2)).unwrap();
    }

    vfs.umount_mounts_except(&keep).unwrap();

    for (dev, path) in keep.iter().enumerate() {
        assert_eq!(vfs.stat("/", path, true).unwrap().dev, dev as u64 + 1);
    }
    for path in user_mounts {
        assert!(matches!(vfs.stat("/", path, true), Err(FsError::NotFound)));
    }
}
