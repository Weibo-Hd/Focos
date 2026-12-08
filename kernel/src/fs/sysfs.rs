//! 每个共享块设备的缓存配置和遥测。

use alloc::{
    format,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};

use crate::block::{BlockDeviceTelemetry, CacheConfigError, SharedBlockDevice};

use super::{DirEntry, Filesystem, FsError, FsStats, Metadata, NodeKind};

const SYS_ROOT_INO: u64 = 1;
const SYS_BLOCK_DIR_INO: u64 = 2;
const DEVICE_BASE: u64 = 16;
const DEVICE_STRIDE: u64 = 16;

const FILES: [&str; 3] = ["stats", "cache_blocks", "reset"];

pub struct SysFs {
    block_devices: Vec<(String, Arc<dyn SharedBlockDevice>)>,
}

impl SysFs {
    pub fn new(block_devices: Vec<(String, Arc<dyn SharedBlockDevice>)>) -> Self {
        Self { block_devices }
    }

    fn device_inode(idx: usize) -> u64 {
        DEVICE_BASE + idx as u64 * DEVICE_STRIDE
    }

    fn device_node(&self, ino: u64) -> Result<(&dyn SharedBlockDevice, u64), FsError> {
        let offset = ino.checked_sub(DEVICE_BASE).ok_or(FsError::NotFound)?;
        let idx = usize::try_from(offset / DEVICE_STRIDE).map_err(|_| FsError::NotFound)?;
        let node = offset % DEVICE_STRIDE;
        let (_, dev) = self
            .block_devices
            .get(idx)
            .filter(|_| node <= 3)
            .ok_or(FsError::NotFound)?;
        Ok((&**dev, node))
    }

    fn file_text(&self, ino: u64) -> Result<String, FsError> {
        if matches!(ino, SYS_ROOT_INO | SYS_BLOCK_DIR_INO) {
            return Err(FsError::IsADirectory);
        }
        let (dev, node) = self.device_node(ino)?;
        match node {
            0 => Err(FsError::IsADirectory),
            1 => Ok(render_stats(dev.telemetry().unwrap_or_default())),
            2 => Ok(format!(
                "{}\n",
                dev.telemetry().unwrap_or_default().cache.capacity_blocks
            )),
            3 => Ok("cold|stats\n".to_string()),
            _ => unreachable!(),
        }
    }

    fn writable_node(&self, ino: u64) -> Result<(&dyn SharedBlockDevice, u64), FsError> {
        if matches!(ino, SYS_ROOT_INO | SYS_BLOCK_DIR_INO) {
            return Err(FsError::IsADirectory);
        }
        match self.device_node(ino)? {
            (_, 0) => Err(FsError::IsADirectory),
            (_, 1) => Err(FsError::ReadOnly),
            node => Ok(node),
        }
    }

    fn dir_parent(&self, ino: u64) -> Result<u64, FsError> {
        match ino {
            SYS_ROOT_INO | SYS_BLOCK_DIR_INO => Ok(SYS_ROOT_INO),
            _ if self.device_node(ino)?.1 == 0 => Ok(SYS_BLOCK_DIR_INO),
            _ => Err(FsError::NotADirectory),
        }
    }
}

fn render_stats(telemetry: BlockDeviceTelemetry) -> String {
    let cache = telemetry.cache;
    let ctrl = telemetry.controller.unwrap_or_default();
    format!(
        concat!(
            "cache_enabled={}\n",
            "cache_capacity_blocks={}\n",
            "cache_resident_blocks={}\n",
            "cache_data_budget_bytes={}\n",
            "cache_resident_data_bytes={}\n",
            "cache_metadata_bytes={}\n",
            "cache_total_bytes={}\n",
            "cache_read_requests={}\n",
            "cache_read_hits={}\n",
            "cache_read_misses={}\n",
            "cache_write_requests={}\n",
            "cache_write_hits={}\n",
            "cache_write_misses={}\n",
            "cache_flush_requests={}\n",
            "cache_evictions={}\n",
            "cache_invalidations={}\n",
            "ctrl_present={}\n",
            "ctrl_read_submissions={}\n",
            "ctrl_write_submissions={}\n",
            "ctrl_flush_submissions={}\n",
            "ctrl_read_bytes={}\n",
            "ctrl_write_bytes={}\n",
            "ctrl_failures={}\n",
            "ctrl_retries={}\n",
            "driver_cache_bytes={}\n",
            "driver_readahead_bytes={}\n",
            "driver_buffer_bytes={}\n",
            "total_software_budget_bytes={}\n",
        ),
        u8::from(cache.enabled),
        cache.capacity_blocks,
        cache.resident_blocks,
        cache.data_budget_bytes,
        cache.resident_data_bytes,
        cache.metadata_bytes,
        cache.total_cache_bytes,
        cache.read_requests,
        cache.read_hits,
        cache.read_misses,
        cache.write_requests,
        cache.write_hits,
        cache.write_misses,
        cache.flush_requests,
        cache.evictions,
        cache.invalidations,
        u8::from(telemetry.controller.is_some()),
        ctrl.read_submissions,
        ctrl.write_submissions,
        ctrl.flush_submissions,
        ctrl.read_bytes,
        ctrl.write_bytes,
        ctrl.failures,
        ctrl.retries,
        ctrl.driver_cache_bytes,
        ctrl.driver_readahead_bytes,
        ctrl.driver_buffer_bytes,
        telemetry.total_software_budget_bytes,
    )
}

impl Filesystem for SysFs {
    fn name(&self) -> &'static str {
        "sysfs"
    }

    fn stats(&self) -> Result<FsStats, FsError> {
        Ok(FsStats::pseudo(0x6265_6572, 7, false))
    }

    fn root_inode(&self) -> u64 {
        SYS_ROOT_INO
    }

    fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
        let node = if matches!(ino, SYS_ROOT_INO | SYS_BLOCK_DIR_INO) {
            0
        } else {
            self.device_node(ino)?.1
        };
        let (kind, mode, size) = match node {
            0 => (NodeKind::Directory, 0o040555, 0),
            1 => (
                NodeKind::RegularFile,
                0o100444,
                self.file_text(ino)?.len() as u64,
            ),
            _ => (
                NodeKind::RegularFile,
                0o100644,
                self.file_text(ino)?.len() as u64,
            ),
        };
        Ok(Metadata {
            dev: 7,
            ino,
            kind,
            mode,
            rdev: 0,
            uid: 0,
            gid: 0,
            nlink: if node == 0 { 2 } else { 1 },
            size,
            blocks: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
        })
    }

    fn lookup(&self, parent: u64, name: &str) -> Result<Option<Metadata>, FsError> {
        let dir_parent = self.dir_parent(parent)?;
        let ino = match (parent, name) {
            (_, ".") => Some(parent),
            (_, "..") => Some(dir_parent),
            (SYS_ROOT_INO, "block") => Some(SYS_BLOCK_DIR_INO),
            (SYS_ROOT_INO, _) => None,
            (SYS_BLOCK_DIR_INO, _) => self
                .block_devices
                .iter()
                .position(|(dev_name, _)| dev_name == name)
                .map(Self::device_inode),
            _ => FILES
                .iter()
                .position(|&file| file == name)
                .map(|index| parent + index as u64 + 1),
        };
        ino.map(|ino| self.stat(ino)).transpose()
    }

    fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
        let parent = self.dir_parent(dir_ino)?;
        let entry = |name: &str, ino, kind| DirEntry {
            name: name.to_string(),
            ino,
            kind,
        };
        let directory = NodeKind::Directory;
        let mut entries = alloc::vec![
            entry(".", dir_ino, directory),
            entry("..", parent, directory)
        ];
        match dir_ino {
            SYS_ROOT_INO => entries.push(entry("block", SYS_BLOCK_DIR_INO, directory)),
            SYS_BLOCK_DIR_INO => entries.extend(
                self.block_devices
                    .iter()
                    .enumerate()
                    .map(|(idx, (name, _))| entry(name, Self::device_inode(idx), directory)),
            ),
            _ => {
                entries.extend(FILES.iter().enumerate().map(|(idx, name)| {
                    entry(name, dir_ino + idx as u64 + 1, NodeKind::RegularFile)
                }))
            }
        }
        Ok(entries)
    }

    fn read_at(&self, ino: u64, offset: u64, buf: &mut [u8]) -> Result<usize, FsError> {
        let text = self.file_text(ino)?;
        if offset >= text.len() as u64 {
            return Ok(0);
        }
        let bytes = &text.as_bytes()[offset as usize..];
        let len = buf.len().min(bytes.len());
        buf[..len].copy_from_slice(&bytes[..len]);
        Ok(len)
    }

    fn write_at(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, FsError> {
        let (dev, node) = self.writable_node(ino)?;
        if offset != 0 || !data.is_ascii() {
            return Err(FsError::InvalidInput);
        }
        let input = core::str::from_utf8(data)
            .map_err(|_| FsError::InvalidInput)?
            .trim_ascii();
        match node {
            2 => {
                if input.is_empty() || !input.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(FsError::InvalidInput);
                }
                let capacity = input.parse().map_err(|_| FsError::InvalidInput)?;
                dev.configure_cache(capacity).map_err(|error| match error {
                    CacheConfigError::InvalidCapacity => FsError::InvalidInput,
                    CacheConfigError::NoMemory => FsError::NoMemory,
                    CacheConfigError::Unsupported => FsError::Unsupported,
                })?;
            }
            3 => match input {
                "cold" | "1" => dev.reset_telemetry(true)?,
                "stats" | "0" => dev.reset_telemetry(false)?,
                _ => return Err(FsError::InvalidInput),
            },
            _ => unreachable!(),
        }
        Ok(data.len())
    }

    fn truncate(&self, ino: u64, size: u64) -> Result<(), FsError> {
        self.writable_node(ino)?;
        if size != 0 {
            return Err(FsError::InvalidInput);
        }
        Ok(())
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
        Err(FsError::ReadOnly)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::{
        BLOCK_SIZE, BlockError, CachedBlockDevice, CountingBlockDevice, MutexBlockDevice,
        PartitionBlockDevice, ReadOnlySharedBlockDevice, SparseBlockDevice, fail_slab_allocation,
    };
    use crate::fs::{OpenFlags, TmpFs, Vfs};

    #[test]
    fn sysfs_exposes_stats_and_reconfigures_cache_and_resets_cold() {
        let disk = Arc::new(
            CachedBlockDevice::new(
                CountingBlockDevice::new(SparseBlockDevice::new(8, 8)),
                false,
                2,
            )
            .unwrap(),
        );
        let partition = Arc::new(PartitionBlockDevice::new(disk.clone(), 1, 3).unwrap());
        let device = Arc::new(ReadOnlySharedBlockDevice(partition));
        let bare = Arc::new(MutexBlockDevice::new(SparseBlockDevice::new(1, 1), false));
        let sys = Arc::new(SysFs::new(alloc::vec![
            ("vda2".to_string(), device.clone()),
            ("bare".to_string(), bare),
        ]));
        let vfs = Vfs::new(Arc::new(TmpFs::with_clock(1, Default::default())));
        vfs.mount("/sys", sys.clone()).unwrap();

        let block = sys.lookup(1, "block").unwrap().unwrap();
        let dev = sys.lookup(block.ino, "vda2").unwrap().unwrap();
        assert_eq!(sys.lookup(dev.ino, ".").unwrap(), Some(dev));
        assert_eq!(sys.lookup(dev.ino, "..").unwrap(), Some(block));
        let listing = vfs.read_dir("/", "/sys/block/vda2").unwrap();
        assert_eq!(
            listing
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            [".", "..", "stats", "cache_blocks", "reset"]
        );
        assert_eq!(listing[1].ino, block.ino);
        assert_eq!(
            sys.create_file(dev.ino, "extra", 0o644),
            Err(FsError::ReadOnly)
        );

        let stats_path = "/sys/block/vda2/stats";
        let cache_path = "/sys/block/vda2/cache_blocks";
        let reset_path = "/sys/block/vda2/reset";
        let read = |path, out: &mut [u8]| {
            let file = vfs.open("/", path, OpenFlags::RDONLY, 0).unwrap();
            let n = file.read(out).unwrap();
            assert_eq!(file.read(&mut [0]).unwrap(), 0);
            n
        };
        let open_control = |path| {
            vfs.open("/", path, OpenFlags::WRONLY | OpenFlags::TRUNC, 0)
                .unwrap()
        };
        assert_eq!(device.write_block(0, &[0; BLOCK_SIZE]), Err(BlockError::Io));
        assert_eq!(disk.telemetry().unwrap().cache.write_requests, 0);

        let mut buf = [0; 2048];
        let n = read("/sys/block/bare/stats", &mut buf);
        let text = core::str::from_utf8(&buf[..n]).unwrap();
        assert!(text.contains("ctrl_present=0\n"));
        assert_eq!(
            open_control("/sys/block/bare/cache_blocks").write(b"1"),
            Err(FsError::Unsupported)
        );
        let n = read(reset_path, &mut buf);
        assert_eq!(&buf[..n], b"cold|stats\n");

        let control = open_control(cache_path);
        assert_eq!(control.write(b" 4\n"), Ok(3));
        assert_eq!(control.write(b"2"), Err(FsError::InvalidInput));
        assert_eq!(
            open_control(cache_path).write(b"+1"),
            Err(FsError::InvalidInput)
        );
        let n = read(cache_path, &mut buf);
        assert_eq!(&buf[..n], b"4\n");

        let mut sector = [0; BLOCK_SIZE];
        device.read_block(0, &mut sector).unwrap();
        device.read_block(0, &mut sector).unwrap();
        let before = disk.telemetry().unwrap();
        assert_eq!(
            open_control(cache_path).write(b"16385"),
            Err(FsError::InvalidInput)
        );
        assert_eq!(disk.telemetry().unwrap(), before);
        let n = read(stats_path, &mut buf);
        let text = core::str::from_utf8(&buf[..n]).unwrap();
        for line in [
            "cache_enabled=1",
            "cache_capacity_blocks=4",
            "cache_resident_blocks=1",
            "cache_resident_data_bytes=512",
            "cache_read_hits=1",
            "cache_read_misses=1",
            "ctrl_present=1",
            "ctrl_read_submissions=1",
            "ctrl_read_bytes=512",
        ] {
            assert!(text.lines().any(|entry| entry == line), "{line}");
        }
        assert_eq!(text.lines().count(), 28);
        let stats_ino = sys.lookup(dev.ino, "stats").unwrap().unwrap().ino;
        assert_eq!(sys.write_at(stats_ino, 0, b"0"), Err(FsError::ReadOnly));
        let mut prefix = [0; 8];
        assert_eq!(sys.read_at(stats_ino, 6, &mut prefix), Ok(8));
        assert_eq!(&prefix, &text.as_bytes()[6..14]);

        assert_eq!(
            open_control(reset_path).write(b"foo"),
            Err(FsError::InvalidInput)
        );
        assert_eq!(open_control(reset_path).write(b"stats\n"), Ok(6));
        let warm = disk.telemetry().unwrap();
        assert_eq!(warm.cache.resident_blocks, 1);
        assert_eq!(warm.cache.read_requests, 0);
        assert_eq!(warm.controller.unwrap().read_submissions, 0);
        device.read_block(0, &mut sector).unwrap();
        assert_eq!(disk.telemetry().unwrap().cache.read_hits, 1);
        assert_eq!(open_control(reset_path).write(b"cold\n"), Ok(5));
        let cold = disk.telemetry().unwrap();
        assert_eq!(cold.cache.resident_blocks, 0);
        assert_eq!(cold.cache.read_requests, 0);
        assert_eq!(cold.controller.unwrap().read_submissions, 0);
        device.read_block(0, &mut sector).unwrap();
        assert_eq!(
            disk.telemetry()
                .unwrap()
                .controller
                .unwrap()
                .read_submissions,
            1
        );
    }

    #[test]
    fn sysfs_cache_reconfigure_reports_enomem_and_falls_back_to_bypass() {
        let disk =
            Arc::new(CachedBlockDevice::new(SparseBlockDevice::new(1, 1), false, 2).unwrap());
        disk.read_block(0, &mut [0; BLOCK_SIZE]).unwrap();
        assert_eq!(disk.telemetry().unwrap().cache.resident_blocks, 1);

        let sys = Arc::new(SysFs::new(alloc::vec![("vda".to_string(), disk)]));
        let vfs = Vfs::new(Arc::new(TmpFs::with_clock(1, Default::default())));
        vfs.mount("/sys", sys).unwrap();
        let cache_path = "/sys/block/vda/cache_blocks";
        let control = vfs
            .open("/", cache_path, OpenFlags::WRONLY | OpenFlags::TRUNC, 0)
            .unwrap();
        fail_slab_allocation(3);
        assert_eq!(control.write(b"4"), Err(FsError::NoMemory));
        assert_eq!(FsError::NoMemory.to_errno(), 12);

        let read_control = vfs.open("/", cache_path, OpenFlags::RDONLY, 0).unwrap();
        let mut buf = [0; 2048];
        let n = read_control.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"0\n");
        let stats = vfs
            .open("/", "/sys/block/vda/stats", OpenFlags::RDONLY, 0)
            .unwrap();
        let n = stats.read(&mut buf).unwrap();
        assert!(
            core::str::from_utf8(&buf[..n])
                .unwrap()
                .lines()
                .any(|line| line == "cache_enabled=0")
        );
    }
}
