//! 架构无关的 `/dev` 与 `/proc` 伪文件系统后端。

use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use crate::block::{BLOCK_SIZE, SharedBlockDevice};
use crate::fs::error::FsError;
use crate::fs::vfs::{DirEntry, Filesystem, LoopControl, LoopDevice, Metadata, NodeKind};

const DEV_FS_DEV_ID: u64 = 2;
const DEV_ROOT_INO: u64 = 1;
const DEV_NULL_INO: u64 = 2;
const DEV_ZERO_INO: u64 = 3;
const DEV_CONSOLE_INO: u64 = 4;
const DEV_RTC_INO: u64 = 5;
const DEV_URANDOM_INO: u64 = 6;
const DEV_RANDOM_INO: u64 = 7;
const DEV_MISC_INO: u64 = 8;
const DEV_LOOP_CTL_INO: u64 = 9;
/// `/dev/tty` 单独一个 inode：设备号是 5:0，但 I/O 仍走同一个控制台。
const DEV_TTY_INO: u64 = 10;
const DEV_BLOCK_INO_BASE: u64 = 16;
const DEV_LOOP_INO_BASE: u64 = 0x1000;

/// 控制台 I/O 回调接口，用于隔离 `/dev/console` 与底层架构/驱动。
pub trait ConsoleIo: Send + Sync {
    /// 查询不能消耗下一次 read 可取得的字节。
    fn read_ready(&self) -> bool;
    fn read(&self, buf: &mut [u8]) -> Result<usize, FsError>;
    fn write(&self, data: &[u8]) -> Result<usize, FsError>;
}

/// 默认无输入、丢弃输出的占位控制台（供 host 单测或早期启动使用）。
pub struct NullConsole;

impl ConsoleIo for NullConsole {
    fn read_ready(&self) -> bool {
        true // read 立即返回 EOF
    }

    fn read(&self, _buf: &mut [u8]) -> Result<usize, FsError> {
        Ok(0)
    }

    fn write(&self, data: &[u8]) -> Result<usize, FsError> {
        Ok(data.len())
    }
}

/// 字符设备号，按 glibc 的 `gnu_dev_makedev` 编码：`(major & 0xfff) << 8 | (minor & 0xff)`。
/// glibc 的 `daemon()` 会打开 `/dev/null` 再 `fstat` 比对 `st_rdev == makedev(1, 3)`，
/// 对不上就返回 `ENODEV`，所以这里必须给真实设备号。
fn dev_rdev(ino: u64) -> u64 {
    /// 完整的 64 位 `gnu_dev_makedev`：major 的高位落在 32 位以上，
    /// minor 超过 8 位的部分从第 12 位起，编码必须和 `dev_major`/`dev_minor` 对称。
    const fn make(major: u32, minor: u32) -> u64 {
        let major = major as u64;
        let minor = minor as u64;
        (minor & 0xff) | ((major & 0xfff) << 8) | ((minor & !0xff) << 12) | ((major & !0xfff) << 32)
    }
    match ino {
        DEV_NULL_INO => make(1, 3),
        DEV_ZERO_INO => make(1, 5),
        DEV_RANDOM_INO => make(1, 8),
        DEV_URANDOM_INO => make(1, 9),
        DEV_CONSOLE_INO => make(5, 1),
        DEV_TTY_INO => make(5, 0),
        // `/dev/loop-control` 是 Linux 标准的 10:237 字符设备。
        DEV_LOOP_CTL_INO => make(10, 237),
        DEV_RTC_INO => make(10, 135),
        // 块设备按槽位区分。主设备号 254 来自 Linux 的动态块设备主号
        // （`register_blkdev(0, ...)` 分配，virtio-blk 在常见发行版上就是 254），
        // 不是软盘用的 2；本项目没有自定义分配，沿用这个取值并记在此处。
        // 次设备号直接用槽位序号，槽位在注册顺序里固定，所以设备号稳定可区分。
        ino if (DEV_BLOCK_INO_BASE..DEV_LOOP_INO_BASE).contains(&ino) => {
            make(254, (ino - DEV_BLOCK_INO_BASE) as u32)
        }
        // loop 设备主设备号 7，次设备号从 0 起。
        ino if ino >= DEV_LOOP_INO_BASE => make(7, (ino - DEV_LOOP_INO_BASE) as u32),
        _ => 0,
    }
}

/// `/dev` 伪文件系统：提供 `null`、`zero`、`console`、`tty`、`rtc0`/`misc/rtc`、`urandom`/`random`、`loop-control`/`loop*` 及注册的块设备节点。
pub struct DevFs {
    console: Arc<dyn ConsoleIo>,
    block_devices: Vec<(String, Arc<dyn SharedBlockDevice>)>,
    loops: LoopControl,
    rng: Option<fn(&mut [u8])>,
}

impl DevFs {
    pub fn new(console: Arc<dyn ConsoleIo>) -> Self {
        Self {
            console,
            block_devices: Vec::new(),
            loops: LoopControl::new(),
            rng: None,
        }
    }

    pub fn with_block_devices(
        console: Arc<dyn ConsoleIo>,
        block_devices: Vec<(String, Arc<dyn SharedBlockDevice>)>,
    ) -> Self {
        Self {
            console,
            block_devices,
            loops: LoopControl::new(),
            rng: None,
        }
    }

    pub fn with_rng(mut self, rng: fn(&mut [u8])) -> Self {
        self.rng = Some(rng);
        self
    }

    pub fn loop_ino(nr: u32) -> u64 {
        DEV_LOOP_INO_BASE + u64::from(nr)
    }

    fn block_slot(&self, ino: u64) -> Option<(&str, &Arc<dyn SharedBlockDevice>)> {
        if ino >= DEV_LOOP_INO_BASE {
            return None;
        }
        let idx = usize::try_from(ino.checked_sub(DEV_BLOCK_INO_BASE)?).ok()?;
        let (name, dev) = self.block_devices.get(idx)?;
        Some((name.as_str(), dev))
    }

    fn loop_slot(&self, ino: u64) -> Option<Arc<LoopDevice>> {
        let nr = u32::try_from(ino.checked_sub(DEV_LOOP_INO_BASE)?).ok()?;
        self.loops.get(nr)
    }

    /// 判断元数据是否指向本伪文件系统提供的 RTC 字符设备节点。
    pub fn is_rtc_node(meta: &Metadata) -> bool {
        meta.kind == NodeKind::CharDevice && meta.dev == DEV_FS_DEV_ID && meta.ino == DEV_RTC_INO
    }

    fn dev_meta(ino: u64, kind: NodeKind, mode: u16) -> Metadata {
        Metadata {
            dev: DEV_FS_DEV_ID,
            ino,
            kind,
            mode,
            rdev: dev_rdev(ino),
            uid: 0,
            gid: 0,
            nlink: if kind == NodeKind::Directory { 2 } else { 1 },
            size: 0,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
        }
    }
}

impl Filesystem for DevFs {
    fn console_io(&self, ino: u64) -> Option<&dyn ConsoleIo> {
        matches!(ino, DEV_CONSOLE_INO | DEV_TTY_INO).then_some(self.console.as_ref())
    }

    fn block_device(&self, ino: u64) -> Option<Arc<dyn SharedBlockDevice>> {
        if let Some(loop_dev) = self.loop_slot(ino) {
            return Some(loop_dev);
        }
        self.block_slot(ino).map(|(_, dev)| dev.clone())
    }

    fn loop_device(&self, ino: u64) -> Option<Arc<LoopDevice>> {
        self.loop_slot(ino)
    }

    fn loop_control(&self, ino: u64) -> Option<&LoopControl> {
        (ino == DEV_LOOP_CTL_INO).then_some(&self.loops)
    }

    fn stats(&self) -> Result<super::FsStats, FsError> {
        Ok(super::FsStats::devtmpfs())
    }

    fn name(&self) -> &'static str {
        "devtmpfs"
    }

    fn root_inode(&self) -> u64 {
        DEV_ROOT_INO
    }

    fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
        match ino {
            DEV_ROOT_INO | DEV_MISC_INO => Ok(Self::dev_meta(ino, NodeKind::Directory, 0o040755)),
            DEV_NULL_INO | DEV_ZERO_INO | DEV_URANDOM_INO | DEV_RANDOM_INO => {
                Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020666))
            }
            DEV_CONSOLE_INO => Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020620)),
            DEV_TTY_INO => Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020666)),
            DEV_RTC_INO => Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020644)),
            DEV_LOOP_CTL_INO => Ok(Self::dev_meta(ino, NodeKind::CharDevice, 0o020660)),
            _ => {
                let dev = self.block_device(ino).ok_or(FsError::NotFound)?;
                let mut meta = Self::dev_meta(ino, NodeKind::BlockDevice, 0o060660);
                let blocks = dev.block_count();
                meta.blocks = blocks;
                meta.size = blocks.saturating_mul(BLOCK_SIZE as u64);
                Ok(meta)
            }
        }
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        if parent == DEV_MISC_INO {
            let ino = match name {
                "." => DEV_MISC_INO,
                ".." => DEV_ROOT_INO,
                "rtc" => DEV_RTC_INO,
                _ => return Ok(None),
            };
            return self.stat(ino).map(Some);
        }
        if parent != DEV_ROOT_INO {
            return Err(FsError::NotADirectory);
        }
        let ino = match name {
            "." | ".." => DEV_ROOT_INO,
            "null" => DEV_NULL_INO,
            "zero" => DEV_ZERO_INO,
            "console" => DEV_CONSOLE_INO,
            "tty" => DEV_TTY_INO,
            "rtc0" | "rtc" => DEV_RTC_INO,
            "urandom" => DEV_URANDOM_INO,
            "random" => DEV_RANDOM_INO,
            "misc" => DEV_MISC_INO,
            "loop-control" => DEV_LOOP_CTL_INO,
            other => {
                if let Some(rest) = other.strip_prefix("loop")
                    && !rest.is_empty()
                    && rest.bytes().all(|b| b.is_ascii_digit())
                    && (rest == "0" || !rest.starts_with('0'))
                    && let Ok(nr) = rest.parse::<u32>()
                    && self.loops.get(nr).is_some()
                {
                    DEV_LOOP_INO_BASE + u64::from(nr)
                } else if let Some(idx) = self.block_devices.iter().position(|(n, _)| n == other) {
                    DEV_BLOCK_INO_BASE + idx as u64
                } else {
                    return Ok(None);
                }
            }
        };
        self.stat(ino).map(Some)
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        if dir_ino == DEV_MISC_INO {
            return Ok(vec![
                DirEntry {
                    ino: DEV_MISC_INO,
                    kind: NodeKind::Directory,
                    name: ".".to_string(),
                },
                DirEntry {
                    ino: DEV_ROOT_INO,
                    kind: NodeKind::Directory,
                    name: "..".to_string(),
                },
                DirEntry {
                    ino: DEV_RTC_INO,
                    kind: NodeKind::CharDevice,
                    name: "rtc".to_string(),
                },
            ]);
        }
        if dir_ino != DEV_ROOT_INO {
            return Err(FsError::NotADirectory);
        }
        let mut entries = vec![
            DirEntry {
                ino: DEV_ROOT_INO,
                kind: NodeKind::Directory,
                name: ".".to_string(),
            },
            DirEntry {
                ino: DEV_ROOT_INO,
                kind: NodeKind::Directory,
                name: "..".to_string(),
            },
            DirEntry {
                ino: DEV_NULL_INO,
                kind: NodeKind::CharDevice,
                name: "null".to_string(),
            },
            DirEntry {
                ino: DEV_ZERO_INO,
                kind: NodeKind::CharDevice,
                name: "zero".to_string(),
            },
            DirEntry {
                ino: DEV_CONSOLE_INO,
                kind: NodeKind::CharDevice,
                name: "console".to_string(),
            },
            DirEntry {
                ino: DEV_TTY_INO,
                kind: NodeKind::CharDevice,
                name: "tty".to_string(),
            },
            DirEntry {
                ino: DEV_RTC_INO,
                kind: NodeKind::CharDevice,
                name: "rtc0".to_string(),
            },
            DirEntry {
                ino: DEV_URANDOM_INO,
                kind: NodeKind::CharDevice,
                name: "urandom".to_string(),
            },
            DirEntry {
                ino: DEV_RANDOM_INO,
                kind: NodeKind::CharDevice,
                name: "random".to_string(),
            },
            DirEntry {
                ino: DEV_MISC_INO,
                kind: NodeKind::Directory,
                name: "misc".to_string(),
            },
            DirEntry {
                ino: DEV_LOOP_CTL_INO,
                kind: NodeKind::CharDevice,
                name: "loop-control".to_string(),
            },
        ];
        for (idx, (name, _)) in self.block_devices.iter().enumerate() {
            entries.push(DirEntry {
                ino: DEV_BLOCK_INO_BASE + idx as u64,
                kind: NodeKind::BlockDevice,
                name: name.clone(),
            });
        }
        for nr in self.loops.list() {
            entries.push(DirEntry {
                ino: DEV_LOOP_INO_BASE + u64::from(nr),
                kind: NodeKind::BlockDevice,
                name: format!("loop{nr}"),
            });
        }
        Ok(entries)
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        match ino {
            DEV_NULL_INO => Ok(0),
            DEV_ZERO_INO => {
                buf.fill(0);
                Ok(buf.len())
            }
            DEV_CONSOLE_INO | DEV_TTY_INO => self.console.read(buf),
            DEV_RTC_INO | DEV_LOOP_CTL_INO => Err(FsError::InvalidInput),
            DEV_URANDOM_INO | DEV_RANDOM_INO => {
                if let Some(fill) = self.rng {
                    fill(buf);
                } else {
                    static FALLBACK: spin::Mutex<u64> = spin::Mutex::new(0x9e37_79b9_7f4a_7c15);
                    let mut st = FALLBACK.lock();
                    for chunk in buf.chunks_mut(8) {
                        *st = st.wrapping_add(0x9e37_79b9_7f4a_7c15);
                        let mut z = *st;
                        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                        z ^= z >> 31;
                        let bytes = z.to_le_bytes();
                        chunk.copy_from_slice(&bytes[..chunk.len()]);
                    }
                }
                Ok(buf.len())
            }
            DEV_ROOT_INO | DEV_MISC_INO => Err(FsError::IsADirectory),
            _ => {
                let dev = self.block_device(ino).ok_or(FsError::NotFound)?;
                let total = dev.block_count().saturating_mul(BLOCK_SIZE as u64);
                if buf.is_empty() || offset >= total {
                    return Ok(0);
                }
                let to_read = (total - offset).min(buf.len() as u64) as usize;
                let mut sec = [0u8; BLOCK_SIZE];
                let mut done = 0;
                while done < to_read {
                    let pos = offset + done as u64;
                    let blk = pos / BLOCK_SIZE as u64;
                    let off = (pos % BLOCK_SIZE as u64) as usize;
                    let take = (BLOCK_SIZE - off).min(to_read - done);
                    dev.read_block(blk, &mut sec)?;
                    buf[done..done + take].copy_from_slice(&sec[off..off + take]);
                    done += take;
                }
                Ok(to_read)
            }
        }
    }

    fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        match ino {
            DEV_NULL_INO | DEV_ZERO_INO | DEV_URANDOM_INO | DEV_RANDOM_INO => Ok(data.len()),
            DEV_CONSOLE_INO | DEV_TTY_INO => self.console.write(data),
            DEV_RTC_INO | DEV_LOOP_CTL_INO => Err(FsError::InvalidInput),
            DEV_ROOT_INO | DEV_MISC_INO => Err(FsError::IsADirectory),
            _ => {
                let dev = self.block_device(ino).ok_or(FsError::NotFound)?;
                if dev.read_only() {
                    return Err(FsError::ReadOnly);
                }
                let total = dev.block_count().saturating_mul(BLOCK_SIZE as u64);
                if data.is_empty() {
                    return Ok(0);
                }
                if offset >= total {
                    return Err(FsError::NoSpace);
                }
                let to_write = (total - offset).min(data.len() as u64) as usize;
                let mut sec = [0u8; BLOCK_SIZE];
                let mut done = 0;
                while done < to_write {
                    let pos = offset + done as u64;
                    let blk = pos / BLOCK_SIZE as u64;
                    let off = (pos % BLOCK_SIZE as u64) as usize;
                    let put = (BLOCK_SIZE - off).min(to_write - done);
                    if off != 0 || put != BLOCK_SIZE {
                        dev.read_block(blk, &mut sec)?;
                    }
                    sec[off..off + put].copy_from_slice(&data[done..done + put]);
                    dev.write_block(blk, &sec)?;
                    done += put;
                }
                Ok(to_write)
            }
        }
    }

    fn truncate(&self, ino: u64, _size: u64) -> Result<(), FsError> {
        match ino {
            DEV_NULL_INO | DEV_ZERO_INO | DEV_CONSOLE_INO | DEV_TTY_INO | DEV_RTC_INO
            | DEV_URANDOM_INO | DEV_RANDOM_INO | DEV_LOOP_CTL_INO => Err(FsError::InvalidInput),
            DEV_ROOT_INO | DEV_MISC_INO => Err(FsError::IsADirectory),
            _ if self.block_device(ino).is_some() => Err(FsError::InvalidInput),
            _ => Err(FsError::NotFound),
        }
    }

    fn create_file(&self, _parent: u64, _name: &str, _mode: u16) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn create_dir(&self, _parent: u64, _name: &str, _mode: u16) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn create_symlink(
        &self,
        _parent: u64,
        _name: &str,
        _target: &str,
    ) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn read_symlink(&self, _ino: u64) -> Result<String, FsError> {
        Err(FsError::InvalidInput)
    }

    fn hard_link(&self, _target: u64, _parent: u64, _name: &str) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn unlink(&self, _parent: u64, _name: &str) -> Result<(u64, bool), FsError> {
        Err(FsError::ReadOnly)
    }

    fn rmdir(&self, _parent: u64, _name: &str) -> Result<(u64, bool), FsError> {
        Err(FsError::ReadOnly)
    }

    fn reap_unlinked(&self, _ino: u64) -> Result<(), FsError> {
        Ok(())
    }

    fn rename(
        &self,
        _old_parent: u64,
        _old_name: &str,
        _new_parent: u64,
        _new_name: &str,
    ) -> Result<Option<(u64, bool)>, FsError> {
        Err(FsError::ReadOnly)
    }

    fn sync(&self) -> Result<(), FsError> {
        Ok(())
    }
}

const PROC_ROOT_INO: u64 = 1;
const PROC_MOUNTS_INO: u64 = 2;
const PROC_MEMINFO_INO: u64 = 3;
const PROC_VERSION_INO: u64 = 4;
const PROC_CPUINFO_INO: u64 = 5;
const PROC_SYS_INO: u64 = 6;
const PROC_SYS_KERNEL_INO: u64 = 7;
const PROC_PID_MAX_INO: u64 = 8;
const PROC_SELF_INO: u64 = 9;
const PROC_SELF_STAT_INO: u64 = 10;
const PROC_SELF_STATUS_INO: u64 = 11;
const PROC_SELF_MAPS_INO: u64 = 12;
const PROC_SELF_FD_INO: u64 = 13;
const PROC_CMDLINE_INO: u64 = 14;
const PROC_SELF_MOUNTS_INO: u64 = 15;
const PROC_NGROUPS_MAX_INO: u64 = 16;
const PROC_TAINTED_INO: u64 = 17;
const PROC_SYS_FS_INO: u64 = 18;
const PROC_PIPE_MAX_SIZE_INO: u64 = 19;
const PROC_SHMMAX_INO: u64 = 20;
const PROC_SHMALL_INO: u64 = 21;
const PROC_SHMMNI_INO: u64 = 22;
const PROC_PID_DIR_BASE: u64 = 0x10000;
const PROC_PID_STAT_BASE: u64 = 0x20000;
const PROC_PID_STATUS_BASE: u64 = 0x30000;
const PROC_PID_MOUNTS_BASE: u64 = 0x40000;
const PROC_PID_MAPS_BASE: u64 = 0x50000;
const PROC_PID_FD_BASE: u64 = 0x60000;
const PROC_FD_LINK_TAG: u64 = 1u64 << 48;
const PROC_FD_LINK_MAX_FD: usize = 0x00ff_ffff;
const PROC_PID_LIMIT: u64 = 32768;
const PROC_NGROUPS_LIMIT: usize = 65536;

#[derive(Clone, Debug)]
pub struct ProcTaskStatus {
    pub name: String,
    pub state: &'static str,
    pub tgid: u64,
    pub pid: u64,
    pub ppid: u64,
    pub uid: [u32; 4],
    pub gid: [u32; 4],
    pub groups: Arc<[u32]>,
    pub vm_lck_kib: u64,
    pub threads: usize,
}

impl ProcTaskStatus {
    fn render_status(&self) -> String {
        let [u0, u1, u2, u3] = self.uid;
        let [g0, g1, g2, g3] = self.gid;
        let mut text = format!(
            "Name:\t{}\nState:\t{}\nTgid:\t{}\nPid:\t{}\nPPid:\t{}\nUid:\t{u0}\t{u1}\t{u2}\t{u3}\nGid:\t{g0}\t{g1}\t{g2}\t{g3}\nGroups:\t",
            self.name, self.state, self.tgid, self.pid, self.ppid,
        );
        if self.groups.is_empty() {
            text.push(' ');
        } else {
            for gid in self.groups.iter() {
                write!(text, "{gid} ").unwrap();
            }
        }
        writeln!(
            text,
            "\nVmLck:\t{} kB\nThreads:\t{}",
            self.vm_lck_kib, self.threads
        )
        .unwrap();
        text
    }

    fn render_stat(&self) -> String {
        let state = self.state.split_ascii_whitespace().next().unwrap_or("S");
        format!(
            "{} ({}) {state} {} {} {} 0 -1 0 0 0 0 0 0 0 0 0 20 0 {} 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0\n",
            self.tgid, self.name, self.ppid, self.tgid, self.tgid, self.threads,
        )
    }
}

/// `/proc` 动态状态提供方，返回真实的内核运行时状态。
pub trait ProcStateProvider: Send + Sync {
    /// 返回 `/proc/mounts` 的实时挂载表文本。
    fn mounts_text(&self) -> String;
    fn pid_mounts_text(&self, _pid: u64) -> Option<String> {
        None
    }
    fn self_status(&self) -> Option<ProcTaskStatus> {
        None
    }
    fn pid_status(&self, _pid: u64) -> Option<ProcTaskStatus> {
        None
    }
    fn cmdline(&self) -> String {
        String::from("\n")
    }
    /// 返回当前可用物理内存（KiB）与总物理内存（KiB）。
    fn memory_kib(&self) -> (u64, u64);
    /// 查询给定 TGID 的进程是否真实存在（存活或尚未回收的僵尸）。
    fn pid_exists(&self, _pid: u64) -> bool {
        false
    }
    /// 返回当前调用方进程的 TGID（用于将 `/proc/self/{maps,fd}` 绑定到打开时的具体 PID）。
    fn current_pid(&self) -> Option<u64> {
        None
    }
    /// 返回 `/proc/{self,<pid>}/maps` 内容（由调用方按 ptrace-read 规则校验权限）。
    fn pid_maps(&self, _pid: Option<u64>) -> Result<String, FsError> {
        Err(FsError::NotFound)
    }
    /// 返回 `/proc/{self,<pid>}/fd` 目录中的打开 fd 编号列表（按 ptrace-read 规则校验权限）。
    fn pid_fds(&self, _pid: Option<u64>) -> Result<Vec<usize>, FsError> {
        Err(FsError::NotFound)
    }
    /// 返回 `/proc/{self,<pid>}/fd/<fd>` 符号链接元数据权限位（仅检查 fd 存在性，不触发 ptrace-read）。
    fn pid_fd_mode(&self, _pid: Option<u64>, _fd: usize) -> Option<u16> {
        None
    }
    /// 返回 `/proc/{self,<pid>}/fd/<fd>` 符号链接目标（按 ptrace-read 规则校验权限）。
    fn pid_fd_target(&self, _pid: Option<u64>, _fd: usize) -> Result<String, FsError> {
        Err(FsError::NotFound)
    }
    /// 跟随 `/proc/{self,<pid>}/fd/<fd>` 魔法链接时返回底层 VFS 打开文件描述或非 VFS 对象标记。
    fn pid_fd_magic_target(
        &self,
        _pid: Option<u64>,
        _fd: usize,
    ) -> Result<Option<super::MagicLinkTarget>, FsError> {
        Ok(None)
    }
    /// 校验调用方是否具备对目标进程的 ptrace-read 权限（用于 `/proc/<pid>/{maps,fd}` 打开与进入）。
    fn check_pid_ptrace_read(&self, _pid: Option<u64>) -> Result<(), FsError> {
        Ok(())
    }
    /// 返回 `/proc/{self,<pid>}/fd` 目录及其条目的属主 `(uid, gid)`（用于 `0500`/`0700` DAC 校验）。
    fn pid_fd_owner(&self, _pid: Option<u64>) -> Option<(u32, u32)> {
        None
    }
    /// 返回 `(shmmax, shmall, shmmni)` 只读内核常量。
    fn shm_limits(&self) -> (usize, usize, u64) {
        (64 * 1024 * 1024, 16384, 4096)
    }
    /// 返回 `/proc/sys/fs/pipe-max-size` 只读内核常量。
    fn pipe_max_size(&self) -> usize {
        1024 * 1024
    }
}

/// `/proc` 伪文件系统：提供 `mounts`、`meminfo`、`version`、`cpuinfo`、`sys/*` 及 `self`/`<pid>` 统一视图。
pub struct ProcFs {
    provider: Arc<dyn ProcStateProvider>,
}

impl ProcFs {
    pub fn new(provider: Arc<dyn ProcStateProvider>) -> Self {
        Self { provider }
    }

    fn is_dir_ino(&self, ino: u64) -> bool {
        if ino == PROC_SELF_INO {
            return self.provider.current_pid().is_none();
        }
        matches!(
            ino,
            PROC_ROOT_INO | PROC_SYS_INO | PROC_SYS_KERNEL_INO | PROC_SYS_FS_INO | PROC_SELF_FD_INO
        ) || (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&ino)
            || (PROC_PID_FD_BASE + 1..=PROC_PID_FD_BASE + PROC_PID_LIMIT).contains(&ino)
    }

    fn encode_fd_link_ino(pid: Option<u64>, fd: usize) -> Option<u64> {
        if fd > PROC_FD_LINK_MAX_FD {
            return None;
        }
        let pid_bits = match pid {
            None => 0,
            Some(p) if (1..=PROC_PID_LIMIT).contains(&p) => p,
            Some(_) => return None,
        };
        Some(PROC_FD_LINK_TAG | (pid_bits << 24) | (fd as u64))
    }

    fn decode_fd_link_ino(ino: u64) -> Option<(Option<u64>, usize)> {
        if (ino >> 48) != 1 {
            return None;
        }
        let payload = ino & !PROC_FD_LINK_TAG;
        let pid_bits = payload >> 24;
        let fd = (payload & 0x00ff_ffff) as usize;
        let pid = if pid_bits == 0 {
            None
        } else if pid_bits <= PROC_PID_LIMIT {
            Some(pid_bits)
        } else {
            return None;
        };
        Some((pid, fd))
    }

    fn parse_strict_pid(s: &str) -> Option<u64> {
        if s.is_empty() || s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let pid = s.parse::<u64>().ok()?;
        (1..=PROC_PID_LIMIT).contains(&pid).then_some(pid)
    }

    fn parse_strict_fd(s: &str) -> Option<usize> {
        if s.is_empty()
            || !s.bytes().all(|b| b.is_ascii_digit())
            || (s.len() > 1 && s.starts_with('0'))
        {
            return None;
        }
        let fd = s.parse::<usize>().ok()?;
        (fd <= PROC_FD_LINK_MAX_FD).then_some(fd)
    }

    fn render_file(&self, ino: u64) -> Result<String, FsError> {
        match ino {
            PROC_MOUNTS_INO | PROC_SELF_MOUNTS_INO => Ok(self.provider.mounts_text()),
            PROC_CMDLINE_INO => Ok(self.provider.cmdline()),
            ino if (PROC_PID_MOUNTS_BASE + 1..=PROC_PID_MOUNTS_BASE + PROC_PID_LIMIT)
                .contains(&ino) =>
            {
                self.provider
                    .pid_mounts_text(ino - PROC_PID_MOUNTS_BASE)
                    .ok_or(FsError::NotFound)
            }
            PROC_MEMINFO_INO => {
                let (free_kib, total_kib) = self.provider.memory_kib();
                Ok(format!(
                    "MemTotal:       {total_kib} kB\nMemFree:        {free_kib} kB\nMemAvailable:   {free_kib} kB\n"
                ))
            }
            PROC_VERSION_INO => Ok("FocOS version 0.1.0 (Rust no_std)\n".to_string()),
            PROC_CPUINFO_INO => {
                Ok("processor\t: 0\nhart\t\t: 0\nisa\t\t: rv64imafdc\nmmu\t\t: sv39\n\n".to_string())
            }
            PROC_PID_MAX_INO => Ok(format!("{PROC_PID_LIMIT}\n")),
            PROC_NGROUPS_MAX_INO => Ok(format!("{PROC_NGROUPS_LIMIT}\n")),
            PROC_TAINTED_INO => Ok("0\n".to_string()),
            PROC_SHMMAX_INO => Ok(format!("{}\n", self.provider.shm_limits().0)),
            PROC_SHMALL_INO => Ok(format!("{}\n", self.provider.shm_limits().1)),
            PROC_SHMMNI_INO => Ok(format!("{}\n", self.provider.shm_limits().2)),
            PROC_PIPE_MAX_SIZE_INO => Ok(format!("{}\n", self.provider.pipe_max_size())),
            PROC_SELF_MAPS_INO => self.provider.pid_maps(None),
            ino if (PROC_PID_MAPS_BASE + 1..=PROC_PID_MAPS_BASE + PROC_PID_LIMIT)
                .contains(&ino) =>
            {
                self.provider.pid_maps(Some(ino - PROC_PID_MAPS_BASE))
            }
            PROC_SELF_STAT_INO => Ok(self.provider.self_status().map_or_else(
                || "1 (focos) R 0 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0\n".into(),
                |status| status.render_stat(),
            )),
            PROC_SELF_STATUS_INO => Ok(self.provider.self_status().map_or_else(
                || "Name:\tfocos\nState:\tR (running)\nTgid:\t1\nPid:\t1\nPPid:\t0\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nGroups:\t \nVmLck:\t0 kB\nThreads:\t1\n".into(),
                |status| status.render_status(),
            )),
            ino if (PROC_PID_STAT_BASE + 1..=PROC_PID_STAT_BASE + PROC_PID_LIMIT).contains(&ino) => {
                let pid = ino - PROC_PID_STAT_BASE;
                if let Some(status) = self.provider.pid_status(pid) {
                    return Ok(status.render_stat());
                }
                if !self.provider.pid_exists(pid) {
                    return Err(FsError::NotFound);
                }
                Ok(format!(
                    "{pid} (focos) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0\n"
                ))
            }
            ino if (PROC_PID_STATUS_BASE + 1..=PROC_PID_STATUS_BASE + PROC_PID_LIMIT)
                .contains(&ino) =>
            {
                let pid = ino - PROC_PID_STATUS_BASE;
                if let Some(status) = self.provider.pid_status(pid) {
                    return Ok(status.render_status());
                }
                if !self.provider.pid_exists(pid) {
                    return Err(FsError::NotFound);
                }
                Ok(format!(
                    "Name:\tfocos\nState:\tS (sleeping)\nTgid:\t{pid}\nPid:\t{pid}\nPPid:\t1\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nGroups:\t \nVmLck:\t0 kB\nThreads:\t1\n"
                ))
            }
            _ => Err(FsError::NotFound),
        }
    }

    fn proc_meta(ino: u64, kind: NodeKind, mode: u16, size: u64) -> Metadata {
        Metadata {
            dev: 3,
            ino,
            kind,
            mode,
            rdev: 0,
            uid: 0,
            gid: 0,
            nlink: if kind == NodeKind::Directory { 2 } else { 1 },
            size,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
        }
    }
}

impl Filesystem for ProcFs {
    fn stats(&self) -> Result<super::FsStats, FsError> {
        Ok(super::FsStats::pseudo(0x9fa0, 3, true))
    }

    fn name(&self) -> &'static str {
        "proc"
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn root_inode(&self) -> u64 {
        PROC_ROOT_INO
    }

    fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
        if ino == PROC_SELF_INO
            && let Some(pid) = self.provider.current_pid()
        {
            let target = format!("{pid}");
            return Ok(Self::proc_meta(
                ino,
                NodeKind::Symlink,
                0o120777,
                target.len() as u64,
            ));
        }
        if let Some((pid, fd)) = Self::decode_fd_link_ino(ino) {
            let mode = self.provider.pid_fd_mode(pid, fd).unwrap_or(0o120700);
            let mut meta = Self::proc_meta(ino, NodeKind::Symlink, mode, 64);
            if let Some((uid, gid)) = self.provider.pid_fd_owner(pid) {
                meta.uid = uid;
                meta.gid = gid;
            }
            return Ok(meta);
        }
        if ino == PROC_SELF_FD_INO {
            let mut meta = Self::proc_meta(ino, NodeKind::Directory, 0o040500, 0);
            if let Some((uid, gid)) = self.provider.pid_fd_owner(None) {
                meta.uid = uid;
                meta.gid = gid;
            }
            return Ok(meta);
        }
        if (PROC_PID_FD_BASE + 1..=PROC_PID_FD_BASE + PROC_PID_LIMIT).contains(&ino) {
            let pid = ino - PROC_PID_FD_BASE;
            let mut meta = Self::proc_meta(ino, NodeKind::Directory, 0o040500, 0);
            if let Some((uid, gid)) = self.provider.pid_fd_owner(Some(pid)) {
                meta.uid = uid;
                meta.gid = gid;
            }
            return Ok(meta);
        }
        if ino == PROC_SELF_MAPS_INO {
            let mut meta = Self::proc_meta(ino, NodeKind::RegularFile, 0o100444, 0);
            if let Some((uid, gid)) = self.provider.pid_fd_owner(None) {
                meta.uid = uid;
                meta.gid = gid;
            }
            return Ok(meta);
        }
        if (PROC_PID_MAPS_BASE + 1..=PROC_PID_MAPS_BASE + PROC_PID_LIMIT).contains(&ino) {
            let pid = ino - PROC_PID_MAPS_BASE;
            let mut meta = Self::proc_meta(ino, NodeKind::RegularFile, 0o100444, 0);
            if let Some((uid, gid)) = self.provider.pid_fd_owner(Some(pid)) {
                meta.uid = uid;
                meta.gid = gid;
            }
            return Ok(meta);
        }
        if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&ino)
            && !self.provider.pid_exists(ino - PROC_PID_DIR_BASE)
        {
            return Err(FsError::NotFound);
        }
        if self.is_dir_ino(ino) {
            return Ok(Self::proc_meta(ino, NodeKind::Directory, 0o040555, 0));
        }
        let content = self.render_file(ino)?;
        Ok(Self::proc_meta(
            ino,
            NodeKind::RegularFile,
            0o100444,
            content.len() as u64,
        ))
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        if !self.is_dir_ino(parent) {
            return Err(FsError::NotADirectory);
        }
        if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&parent)
            && !self.provider.pid_exists(parent - PROC_PID_DIR_BASE)
        {
            return Err(FsError::NotFound);
        }
        if (PROC_PID_FD_BASE + 1..=PROC_PID_FD_BASE + PROC_PID_LIMIT).contains(&parent)
            && !self.provider.pid_exists(parent - PROC_PID_FD_BASE)
        {
            return Err(FsError::NotFound);
        }
        let ino = match (parent, name) {
            (p, ".") => p,
            (PROC_ROOT_INO | PROC_SYS_INO | PROC_SELF_INO, "..") => PROC_ROOT_INO,
            (PROC_SYS_KERNEL_INO | PROC_SYS_FS_INO, "..") => PROC_SYS_INO,
            (PROC_SELF_FD_INO, "..") => PROC_SELF_INO,
            (p, "..")
                if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) =>
            {
                PROC_ROOT_INO
            }
            (p, "..")
                if (PROC_PID_FD_BASE + 1..=PROC_PID_FD_BASE + PROC_PID_LIMIT).contains(&p) =>
            {
                PROC_PID_DIR_BASE + (p - PROC_PID_FD_BASE)
            }
            (PROC_ROOT_INO, "mounts") => PROC_MOUNTS_INO,
            (PROC_ROOT_INO, "cmdline") => PROC_CMDLINE_INO,
            (PROC_ROOT_INO, "meminfo") => PROC_MEMINFO_INO,
            (PROC_ROOT_INO, "version") => PROC_VERSION_INO,
            (PROC_ROOT_INO, "cpuinfo") => PROC_CPUINFO_INO,
            (PROC_ROOT_INO, "sys") => PROC_SYS_INO,
            (PROC_ROOT_INO, "self") => PROC_SELF_INO,
            (PROC_ROOT_INO, s) => {
                let Some(pid) = Self::parse_strict_pid(s) else {
                    return Ok(None);
                };
                if !self.provider.pid_exists(pid) {
                    return Ok(None);
                }
                PROC_PID_DIR_BASE + pid
            }
            (PROC_SYS_INO, "kernel") => PROC_SYS_KERNEL_INO,
            (PROC_SYS_INO, "fs") => PROC_SYS_FS_INO,
            (PROC_SYS_KERNEL_INO, "pid_max") => PROC_PID_MAX_INO,
            (PROC_SYS_KERNEL_INO, "ngroups_max") => PROC_NGROUPS_MAX_INO,
            (PROC_SYS_KERNEL_INO, "tainted") => PROC_TAINTED_INO,
            (PROC_SYS_KERNEL_INO, "shmmax") => PROC_SHMMAX_INO,
            (PROC_SYS_KERNEL_INO, "shmall") => PROC_SHMALL_INO,
            (PROC_SYS_KERNEL_INO, "shmmni") => PROC_SHMMNI_INO,
            (PROC_SYS_FS_INO, "pipe-max-size") => PROC_PIPE_MAX_SIZE_INO,
            (PROC_SELF_INO, "stat") => PROC_SELF_STAT_INO,
            (PROC_SELF_INO, "mounts") => PROC_SELF_MOUNTS_INO,
            (PROC_SELF_INO, "status") => PROC_SELF_STATUS_INO,
            (PROC_SELF_INO, "maps") => {
                let ino = self
                    .provider
                    .current_pid()
                    .filter(|&p| (1..=PROC_PID_LIMIT).contains(&p))
                    .map_or(PROC_SELF_MAPS_INO, |p| PROC_PID_MAPS_BASE + p);
                return match self.stat(ino) {
                    Ok(meta) => Ok(Some(meta)),
                    Err(FsError::NotFound) => Ok(None),
                    Err(err) => Err(err),
                };
            }
            (PROC_SELF_INO, "fd") => self
                .provider
                .current_pid()
                .filter(|&p| (1..=PROC_PID_LIMIT).contains(&p))
                .map_or(PROC_SELF_FD_INO, |p| PROC_PID_FD_BASE + p),
            (PROC_SELF_FD_INO, s) => {
                let Some(fd) = Self::parse_strict_fd(s) else {
                    return Ok(None);
                };
                let bound_pid = self
                    .provider
                    .current_pid()
                    .filter(|&p| (1..=PROC_PID_LIMIT).contains(&p));
                if self.provider.pid_fd_mode(bound_pid, fd).is_none() {
                    return Ok(None);
                }
                let Some(ino) = Self::encode_fd_link_ino(bound_pid, fd) else {
                    return Ok(None);
                };
                return self.stat(ino).map(Some);
            }
            (p, s) if (PROC_PID_FD_BASE + 1..=PROC_PID_FD_BASE + PROC_PID_LIMIT).contains(&p) => {
                let pid = p - PROC_PID_FD_BASE;
                let Some(fd) = Self::parse_strict_fd(s) else {
                    return Ok(None);
                };
                if self.provider.pid_fd_mode(Some(pid), fd).is_none() {
                    return Ok(None);
                }
                let Some(ino) = Self::encode_fd_link_ino(Some(pid), fd) else {
                    return Ok(None);
                };
                return self.stat(ino).map(Some);
            }
            (p, "mounts")
                if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) =>
            {
                let ino = PROC_PID_MOUNTS_BASE + (p - PROC_PID_DIR_BASE);
                return match self.stat(ino) {
                    Ok(meta) => Ok(Some(meta)),
                    Err(FsError::NotFound) => Ok(None),
                    Err(err) => Err(err),
                };
            }
            (p, "stat")
                if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) =>
            {
                PROC_PID_STAT_BASE + (p - PROC_PID_DIR_BASE)
            }
            (p, "status")
                if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) =>
            {
                PROC_PID_STATUS_BASE + (p - PROC_PID_DIR_BASE)
            }
            (p, "maps")
                if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) =>
            {
                let ino = PROC_PID_MAPS_BASE + (p - PROC_PID_DIR_BASE);
                return match self.stat(ino) {
                    Ok(meta) => Ok(Some(meta)),
                    Err(FsError::NotFound) => Ok(None),
                    Err(err) => Err(err),
                };
            }
            (p, "fd")
                if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) =>
            {
                PROC_PID_FD_BASE + (p - PROC_PID_DIR_BASE)
            }
            _ => return Ok(None),
        };
        self.stat(ino).map(Some)
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        let entry = |ino: u64, kind: NodeKind, name: &str| DirEntry {
            ino,
            kind,
            name: name.to_string(),
        };
        match dir_ino {
            PROC_ROOT_INO => Ok(vec![
                entry(PROC_ROOT_INO, NodeKind::Directory, "."),
                entry(PROC_ROOT_INO, NodeKind::Directory, ".."),
                entry(PROC_MOUNTS_INO, NodeKind::RegularFile, "mounts"),
                entry(PROC_CMDLINE_INO, NodeKind::RegularFile, "cmdline"),
                entry(PROC_MEMINFO_INO, NodeKind::RegularFile, "meminfo"),
                entry(PROC_VERSION_INO, NodeKind::RegularFile, "version"),
                entry(PROC_CPUINFO_INO, NodeKind::RegularFile, "cpuinfo"),
                entry(PROC_SYS_INO, NodeKind::Directory, "sys"),
                entry(
                    PROC_SELF_INO,
                    if self.provider.current_pid().is_some() {
                        NodeKind::Symlink
                    } else {
                        NodeKind::Directory
                    },
                    "self",
                ),
            ]),
            PROC_SYS_INO => Ok(vec![
                entry(PROC_SYS_INO, NodeKind::Directory, "."),
                entry(PROC_ROOT_INO, NodeKind::Directory, ".."),
                entry(PROC_SYS_KERNEL_INO, NodeKind::Directory, "kernel"),
                entry(PROC_SYS_FS_INO, NodeKind::Directory, "fs"),
            ]),
            PROC_SYS_KERNEL_INO => Ok(vec![
                entry(PROC_SYS_KERNEL_INO, NodeKind::Directory, "."),
                entry(PROC_SYS_INO, NodeKind::Directory, ".."),
                entry(PROC_PID_MAX_INO, NodeKind::RegularFile, "pid_max"),
                entry(PROC_NGROUPS_MAX_INO, NodeKind::RegularFile, "ngroups_max"),
                entry(PROC_TAINTED_INO, NodeKind::RegularFile, "tainted"),
                entry(PROC_SHMMAX_INO, NodeKind::RegularFile, "shmmax"),
                entry(PROC_SHMALL_INO, NodeKind::RegularFile, "shmall"),
                entry(PROC_SHMMNI_INO, NodeKind::RegularFile, "shmmni"),
            ]),
            PROC_SYS_FS_INO => Ok(vec![
                entry(PROC_SYS_FS_INO, NodeKind::Directory, "."),
                entry(PROC_SYS_INO, NodeKind::Directory, ".."),
                entry(
                    PROC_PIPE_MAX_SIZE_INO,
                    NodeKind::RegularFile,
                    "pipe-max-size",
                ),
            ]),
            PROC_SELF_INO => Ok(vec![
                entry(PROC_SELF_INO, NodeKind::Directory, "."),
                entry(PROC_ROOT_INO, NodeKind::Directory, ".."),
                entry(PROC_SELF_STAT_INO, NodeKind::RegularFile, "stat"),
                entry(PROC_SELF_MOUNTS_INO, NodeKind::RegularFile, "mounts"),
                entry(PROC_SELF_STATUS_INO, NodeKind::RegularFile, "status"),
                entry(PROC_SELF_MAPS_INO, NodeKind::RegularFile, "maps"),
                entry(PROC_SELF_FD_INO, NodeKind::Directory, "fd"),
            ]),
            PROC_SELF_FD_INO => {
                let fds = self.provider.pid_fds(None)?;
                let mut entries = vec![
                    entry(PROC_SELF_FD_INO, NodeKind::Directory, "."),
                    entry(PROC_SELF_INO, NodeKind::Directory, ".."),
                ];
                for fd in fds {
                    if let Some(ino) = Self::encode_fd_link_ino(None, fd) {
                        entries.push(DirEntry {
                            ino,
                            kind: NodeKind::Symlink,
                            name: format!("{fd}"),
                        });
                    }
                }
                Ok(entries)
            }
            p if (PROC_PID_FD_BASE + 1..=PROC_PID_FD_BASE + PROC_PID_LIMIT).contains(&p) => {
                let pid = p - PROC_PID_FD_BASE;
                if !self.provider.pid_exists(pid) {
                    return Err(FsError::NotFound);
                }
                let fds = self.provider.pid_fds(Some(pid))?;
                let mut entries = vec![
                    entry(p, NodeKind::Directory, "."),
                    entry(PROC_PID_DIR_BASE + pid, NodeKind::Directory, ".."),
                ];
                for fd in fds {
                    if let Some(ino) = Self::encode_fd_link_ino(Some(pid), fd) {
                        entries.push(DirEntry {
                            ino,
                            kind: NodeKind::Symlink,
                            name: format!("{fd}"),
                        });
                    }
                }
                Ok(entries)
            }
            p if (PROC_PID_DIR_BASE + 1..=PROC_PID_DIR_BASE + PROC_PID_LIMIT).contains(&p) => {
                let pid = p - PROC_PID_DIR_BASE;
                if !self.provider.pid_exists(pid) {
                    return Err(FsError::NotFound);
                }
                let mut entries = vec![
                    entry(p, NodeKind::Directory, "."),
                    entry(PROC_ROOT_INO, NodeKind::Directory, ".."),
                    entry(PROC_PID_STAT_BASE + pid, NodeKind::RegularFile, "stat"),
                    entry(PROC_PID_STATUS_BASE + pid, NodeKind::RegularFile, "status"),
                    entry(PROC_PID_MAPS_BASE + pid, NodeKind::RegularFile, "maps"),
                    entry(PROC_PID_FD_BASE + pid, NodeKind::Directory, "fd"),
                ];
                if self.provider.pid_mounts_text(pid).is_some() {
                    entries.push(entry(
                        PROC_PID_MOUNTS_BASE + pid,
                        NodeKind::RegularFile,
                        "mounts",
                    ));
                }
                Ok(entries)
            }
            _ => Err(FsError::NotADirectory),
        }
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        if self.is_dir_ino(ino) {
            return Err(FsError::IsADirectory);
        }
        let content = match self.render_file(ino) {
            Ok(text) => text,
            Err(FsError::NotFound)
                if (PROC_PID_MAPS_BASE + 1..=PROC_PID_MAPS_BASE + PROC_PID_LIMIT)
                    .contains(&ino) =>
            {
                return Ok(0);
            }
            Err(err) => return Err(err),
        };
        let bytes = content.as_bytes();
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= bytes.len() {
            return Ok(0);
        }
        let n = buf.len().min(bytes.len() - start);
        buf[..n].copy_from_slice(&bytes[start..start + n]);
        Ok(n)
    }

    fn write_at(&self, _ino: u64, _offset: u64, _data: &[u8]) -> Result<usize, FsError> {
        Err(FsError::ReadOnly)
    }

    fn truncate(&self, _ino: u64, _size: u64) -> Result<(), FsError> {
        Err(FsError::ReadOnly)
    }

    fn create_file(&self, _parent: u64, _name: &str, _mode: u16) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn create_dir(&self, _parent: u64, _name: &str, _mode: u16) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn create_symlink(
        &self,
        _parent: u64,
        _name: &str,
        _target: &str,
    ) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn read_symlink(&self, ino: u64) -> Result<String, FsError> {
        if ino == PROC_SELF_INO
            && let Some(pid) = self.provider.current_pid()
        {
            return Ok(format!("{pid}"));
        }
        let Some((pid, fd)) = Self::decode_fd_link_ino(ino) else {
            return Err(FsError::InvalidInput);
        };
        self.provider.pid_fd_target(pid, fd)
    }

    fn magic_link_target(&self, ino: u64) -> Result<Option<super::MagicLinkTarget>, FsError> {
        let Some((pid, fd)) = Self::decode_fd_link_ino(ino) else {
            return Ok(None);
        };
        self.provider.pid_fd_magic_target(pid, fd)
    }

    fn on_open(&self, ino: u64, _flags: super::OpenFlags) -> Result<(), FsError> {
        match ino {
            PROC_SELF_MAPS_INO | PROC_SELF_FD_INO => self.provider.check_pid_ptrace_read(None),
            ino if (PROC_PID_MAPS_BASE + 1..=PROC_PID_MAPS_BASE + PROC_PID_LIMIT)
                .contains(&ino) =>
            {
                self.provider
                    .check_pid_ptrace_read(Some(ino - PROC_PID_MAPS_BASE))
            }
            ino if (PROC_PID_FD_BASE + 1..=PROC_PID_FD_BASE + PROC_PID_LIMIT).contains(&ino) => {
                self.provider
                    .check_pid_ptrace_read(Some(ino - PROC_PID_FD_BASE))
            }
            _ => Ok(()),
        }
    }

    fn hard_link(&self, _target: u64, _parent: u64, _name: &str) -> Result<Metadata, FsError> {
        Err(FsError::ReadOnly)
    }

    fn unlink(&self, _parent: u64, _name: &str) -> Result<(u64, bool), FsError> {
        Err(FsError::ReadOnly)
    }

    fn rmdir(&self, _parent: u64, _name: &str) -> Result<(u64, bool), FsError> {
        Err(FsError::ReadOnly)
    }

    fn reap_unlinked(&self, _ino: u64) -> Result<(), FsError> {
        Ok(())
    }

    fn rename(
        &self,
        _old_parent: u64,
        _old_name: &str,
        _new_parent: u64,
        _new_name: &str,
    ) -> Result<Option<(u64, bool)>, FsError> {
        Err(FsError::ReadOnly)
    }

    fn sync(&self) -> Result<(), FsError> {
        Ok(())
    }
}
