//! VFS-001 轻量边界单测（仅覆盖纯逻辑：FD 表与路径/符号链接/只读边界；完整文件语义由官方测试回归验收）。

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::block::{BLOCK_SIZE, BlockDevice, BlockError, MemoryDisk, SparseBlockDevice};
use crate::fs::error::FsError;
use crate::fs::ext4::Ext4Fs;
use crate::fs::fat32::Fat32Fs;
use crate::fs::vfs::{
    DevFs, Ext4Filesystem, Fat32Filesystem, FdTable, FileTime, FsCreds, MAY_EXEC, MAY_READ,
    MAY_WRITE, NullConsole, OpenFlags, SeekFrom, Vfs,
};

struct VecDisk(Vec<u8>);

impl BlockDevice for VecDisk {
    fn block_count(&self) -> u64 {
        (self.0.len() / BLOCK_SIZE) as u64
    }
    fn read_block(&mut self, block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        MemoryDisk::new(&mut self.0)?.read_block(block, buffer)
    }
    fn write_block(&mut self, block: u64, buffer: &[u8]) -> Result<(), BlockError> {
        MemoryDisk::new(&mut self.0)?.write_block(block, buffer)
    }
    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

fn make_ext4_vfs() -> (Vfs, Arc<Ext4Filesystem<VecDisk>>) {
    let disk = Ext4Fs::format(VecDisk(vec![0u8; 32 * 1024 * 1024])).unwrap();
    let root_fs = Arc::new(Ext4Filesystem::new(Ext4Fs::mount(disk).unwrap()));
    (Vfs::new(root_fs.clone()), root_fs)
}

#[test]
fn fd_table_dup_fork_shared_offset_and_unlink_while_open() {
    let (vfs, root_fs) = make_ext4_vfs();
    let f = vfs
        .open(
            "/",
            "/shared.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    assert_eq!(f.write(b"hello world").unwrap(), 11);
    assert_eq!(f.seek(SeekFrom::Start(0)).unwrap(), 0);

    let mut parent = FdTable::new();
    let fd1 = parent.alloc(f, true);
    let fd2 = parent.dup(fd1).unwrap();
    assert!(parent.is_cloexec(fd1).unwrap());
    assert!(!parent.is_cloexec(fd2).unwrap());
    assert_eq!(parent.dup3(fd1, fd1, false), Err(FsError::InvalidInput));

    let mut buf = [0u8; 5];
    assert_eq!(parent.get(fd1).unwrap().read(&mut buf).unwrap(), 5);
    assert_eq!(&buf, b"hello");

    let mut child = parent.fork_clone();
    let mut rest = [0u8; 6];
    assert_eq!(child.get(fd2).unwrap().read(&mut rest).unwrap(), 6);
    assert_eq!(&rest, b" world");

    child.close_cloexec();
    assert_eq!(child.get(fd1).err(), Some(FsError::BadFd));
    assert!(child.get(fd2).is_ok());

    // unlink-while-open：目录项删除后已打开 FD 仍可读，最后一个 FD 关闭时回收。
    vfs.unlink("/", "/shared.txt").unwrap();
    assert_eq!(vfs.stat("/", "/shared.txt", true), Err(FsError::NotFound));
    assert_eq!(child.get(fd2).unwrap().seek(SeekFrom::Start(0)).unwrap(), 0);
    assert_eq!(child.get(fd2).unwrap().read(&mut buf).unwrap(), 5);
    assert_eq!(&buf, b"hello");

    drop(child);
    drop(parent);
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}

#[test]
fn vfs_symlink_dotdot_trailing_slash_and_mount_boundaries() {
    let (vfs, root_fs) = make_ext4_vfs();
    vfs.mount("/dev", Arc::new(DevFs::new(Arc::new(NullConsole))))
        .unwrap();
    vfs.mkdir("/", "/real", 0o755).unwrap();
    vfs.mkdir("/", "/real/sub", 0o755).unwrap();

    let f = vfs
        .open("/", "/real/data", OpenFlags::RDWR | OpenFlags::CREAT, 0o644)
        .unwrap();
    f.write(b"ok").unwrap();
    drop(f);

    // 符号链接展开后再处理 `..`，以及普通文件末尾 `/` 返回 ENOTDIR。
    vfs.symlink("/", "/real/sub", "/alias").unwrap();
    assert!(vfs.stat("/", "/alias/../data", true).is_ok());
    assert_eq!(
        vfs.open("/", "/real/data/", OpenFlags::WRONLY | OpenFlags::TRUNC, 0)
            .err(),
        Some(FsError::NotADirectory)
    );
    assert_eq!(vfs.unlink("/", "/real/data/"), Err(FsError::NotADirectory));

    // 悬空符号链接 + CREAT 创建目标；CREAT|EXCL 返回 AlreadyExists。
    vfs.symlink("/", "/created", "/dangling").unwrap();
    assert_eq!(
        vfs.open(
            "/",
            "/dangling",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::EXCL,
            0o644
        )
        .err(),
        Some(FsError::AlreadyExists)
    );
    drop(
        vfs.open("/", "/dangling", OpenFlags::RDWR | OpenFlags::CREAT, 0o644)
            .unwrap(),
    );
    assert!(vfs.stat("/", "/created", true).is_ok());

    // 符号链接目标末尾 `/` 同样保留目录要求（不截断原文件），`CREAT|DIRECTORY` 返回 EINVAL 且不建文件。
    vfs.symlink("/", "/real/data/", "/link_slash").unwrap();
    assert_eq!(
        vfs.open("/", "/link_slash", OpenFlags::WRONLY | OpenFlags::TRUNC, 0)
            .err(),
        Some(FsError::NotADirectory)
    );
    assert_eq!(vfs.stat("/", "/real/data", true).unwrap().size, 2);
    assert_eq!(
        vfs.open(
            "/",
            "/new_dir_file",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::DIRECTORY,
            0o644
        )
        .err(),
        Some(FsError::InvalidInput)
    );
    assert_eq!(vfs.stat("/", "/new_dir_file", true), Err(FsError::NotFound));

    // 虚拟挂载点在目录枚举中可见、禁止重复 mkdir，活跃挂载点及祖先目录禁止 rmdir/rename (EBUSY)。
    assert!(
        vfs.read_dir("/", "/")
            .unwrap()
            .iter()
            .any(|e| e.name == "dev")
    );
    assert_eq!(vfs.mkdir("/", "/dev", 0o755), Err(FsError::AlreadyExists));
    assert_eq!(vfs.rmdir("/", "/dev"), Err(FsError::Busy));
    assert_eq!(vfs.unlink("/", "/dev"), Err(FsError::Busy));
    assert_eq!(
        vfs.rename("/", "/real/data", "/dev/x"),
        Err(FsError::CrossDevice)
    );

    // 含活动子挂载的目录禁止 rename，普通文件不能作为挂载点。
    vfs.mount(
        "/real/sub/child",
        Arc::new(DevFs::new(Arc::new(NullConsole))),
    )
    .unwrap();
    assert_eq!(vfs.rename("/", "/real", "/moved"), Err(FsError::Busy));
    assert_eq!(
        vfs.mount("/real/data", Arc::new(DevFs::new(Arc::new(NullConsole)))),
        Err(FsError::NotADirectory)
    );
    vfs.umount("/real/sub/child").unwrap();

    vfs.umount("/dev").unwrap();
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}

#[test]
fn vfs_mount_on_case_insensitive_fat32_matches_host_inode_for_all_aliases() {
    let (vfs, root_fs) = make_ext4_vfs();
    vfs.mkdir("/", "/fat", 0o755).unwrap();
    let fat_disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
    let fat_fs = Arc::new(Fat32Filesystem::new(Fat32Fs::mount(fat_disk).unwrap()));
    vfs.mount("/fat", fat_fs).unwrap();

    vfs.mkdir("/", "/fat/Data", 0o755).unwrap();
    vfs.mkdir("/", "/fat/LongMountDir", 0o755).unwrap();
    let under = vfs
        .open(
            "/",
            "/fat/Data/under.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    under.write(b"under").unwrap();
    drop(under);

    // 挂载子文件系统到 /fat/Data（保留大小写拼写），再通过 /fat/data 访问和卸载。
    let sub_disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
    let sub_fs = Arc::new(Fat32Filesystem::new(Fat32Fs::mount(sub_disk).unwrap()));
    vfs.mount_existing_with("/", "/fat/Data", Some(1001), || Ok(sub_fs.clone()))
        .unwrap();

    let mounted = vfs
        .open(
            "/",
            "/fat/Data/mounted.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    mounted.write(b"mounted").unwrap();
    drop(mounted);

    let alias = vfs
        .open("/", "/fat/data/mounted.txt", OpenFlags::RDONLY, 0)
        .unwrap();
    let mut buf = [0u8; 7];
    assert_eq!(alias.read(&mut buf).unwrap(), 7);
    assert_eq!(&buf, b"mounted");
    drop(alias);

    assert_eq!(
        vfs.stat("/", "/fat/data/under.txt", true),
        Err(FsError::NotFound)
    );
    assert_eq!(
        vfs.mount_existing_with("/", "/fat/data", Some(1002), || Ok(sub_fs.clone())),
        Err(FsError::Busy.to_errno())
    );
    assert_eq!(vfs.rmdir("/", "/fat/data"), Err(FsError::Busy));
    assert_eq!(vfs.unlink("/", "/fat/data"), Err(FsError::Busy));
    assert_eq!(
        vfs.read_dir("/", "/fat")
            .unwrap()
            .iter()
            .filter(|e| e.name.eq_ignore_ascii_case("data"))
            .count(),
        1
    );

    vfs.umount_existing("/", "/fat/data", false).unwrap();
    let restored = vfs
        .open("/", "/fat/data/under.txt", OpenFlags::RDONLY, 0)
        .unwrap();
    let mut ubuf = [0u8; 5];
    assert_eq!(restored.read(&mut ubuf).unwrap(), 5);
    assert_eq!(&ubuf, b"under");
    drop(restored);

    // 8.3 短名别名同样受宿主 `(mount_id, ino)` 挂载点识别保护。
    let sub_disk2 = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
    let sub_fs2 = Arc::new(Fat32Filesystem::new(Fat32Fs::mount(sub_disk2).unwrap()));
    vfs.mount_existing_with("/", "/fat/LongMountDir", Some(1003), || Ok(sub_fs2))
        .unwrap();
    let child = vfs
        .open(
            "/",
            "/fat/LONGMO~1/child.txt",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o644,
        )
        .unwrap();
    child.write(b"sfn").unwrap();
    drop(child);
    assert!(vfs.stat("/", "/fat/LongMountDir/child.txt", true).is_ok());

    // 同一 inode 两个独立 O_APPEND FD 并发追加必须按同一锁内原子 EOF 顺序落盘。
    let a1 = vfs
        .open(
            "/",
            "/fat/LONGMO~1/append.txt",
            OpenFlags::WRONLY | OpenFlags::CREAT | OpenFlags::APPEND,
            0o644,
        )
        .unwrap();
    let a2 = vfs
        .open(
            "/",
            "/fat/LongMountDir/append.txt",
            OpenFlags::WRONLY | OpenFlags::APPEND,
            0o644,
        )
        .unwrap();
    assert_eq!(a1.write(b"FIRST").unwrap(), 5);
    assert_eq!(a2.write(b"SECOND").unwrap(), 6);
    drop(a1);
    drop(a2);
    let r = vfs
        .open("/", "/fat/LongMountDir/append.txt", OpenFlags::RDONLY, 0)
        .unwrap();
    let mut abuf = [0u8; 11];
    assert_eq!(r.read(&mut abuf).unwrap(), 11);
    assert_eq!(&abuf, b"FIRSTSECOND");
    drop(r);

    vfs.umount_existing("/", "/fat/LONGMO~1", false).unwrap();

    vfs.umount("/fat").unwrap();
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}

#[test]
fn devfs_block_device_sync_and_truncate_semantics() {
    use crate::block::SharedBlockDevice;
    use crate::fs::vfs::Filesystem;

    struct CustomFlushDev {
        flush_res: fn() -> Result<(), BlockError>,
    }

    impl SharedBlockDevice for CustomFlushDev {
        fn read_only(&self) -> bool {
            false
        }
        fn block_count(&self) -> u64 {
            16
        }
        fn read_block(&self, _block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
            buffer.fill(0);
            Ok(())
        }
        fn write_block(&self, _block: u64, _buffer: &[u8]) -> Result<(), BlockError> {
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockError> {
            (self.flush_res)()
        }
    }

    let (vfs, root_fs) = make_ext4_vfs();
    let dev_fs = Arc::new(DevFs::with_block_devices(
        Arc::new(NullConsole),
        vec![
            (
                "unsup".into(),
                Arc::new(CustomFlushDev {
                    flush_res: || Err(BlockError::Unsupported),
                }),
            ),
            (
                "iofail".into(),
                Arc::new(CustomFlushDev {
                    flush_res: || Err(BlockError::Io),
                }),
            ),
        ],
    ));
    vfs.mount("/dev", dev_fs.clone()).unwrap();

    let unsup_fd = vfs.open("/", "/dev/unsup", OpenFlags::RDWR, 0).unwrap();
    assert_eq!(unsup_fd.sync(), Ok(()));
    assert_eq!(
        dev_fs.truncate(unsup_fd.ino(), 0),
        Err(FsError::InvalidInput)
    );
    drop(unsup_fd);

    let iofail_fd = vfs.open("/", "/dev/iofail", OpenFlags::RDWR, 0).unwrap();
    assert_eq!(iofail_fd.sync(), Err(FsError::Io));
    drop(iofail_fd);

    vfs.umount("/dev").unwrap();
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}

fn tmpfs(dev: u64) -> Arc<super::TmpFs> {
    Arc::new(super::TmpFs::with_clock(dev, super::FsClock::default()))
}

#[test]
fn mount_namespace_shared_by_clone_and_isolated_by_clone_namespace() {
    let parent = Vfs::new(tmpfs(1));
    let shared = parent.clone();
    parent.mkdir("/", "/mnt", 0o755).unwrap();
    let child = parent.clone_namespace();
    assert!(Arc::ptr_eq(parent.namespace(), shared.namespace()));
    assert_ne!(child.namespace().id(), parent.namespace().id());
    assert!(Arc::ptr_eq(
        child.namespace().core(),
        parent.namespace().core()
    ));

    let file = parent
        .open("/", "/shared", OpenFlags::CREAT | OpenFlags::RDWR, 0o644)
        .unwrap();
    let child_file = child.open("/", "/shared", OpenFlags::RDWR, 0).unwrap();
    assert_ne!(file.mount_identity().0, child_file.mount_identity().0);
    assert_eq!(file.identity(), child_file.identity());
    file.write(b"parent").unwrap();
    let mut data = [0; 6];
    assert_eq!(child_file.read(&mut data).unwrap(), 6);
    assert_eq!(&data, b"parent");
    child_file.write_at(0, b"child!").unwrap();
    file.read_at(0, &mut data).unwrap();
    assert_eq!(&data, b"child!");

    shared.mount("/mnt", tmpfs(2)).unwrap();
    assert_eq!(parent.stat("/", "/mnt", true).unwrap().dev, 2);
    assert_eq!(child.stat("/", "/mnt", true).unwrap().dev, 1);
    child.mount("/mnt", tmpfs(3)).unwrap();
    assert_eq!(child.stat("/", "/mnt", true).unwrap().dev, 3);
    parent.umount("/mnt").unwrap();
    assert_eq!(shared.stat("/", "/mnt", true).unwrap().dev, 1);
    assert_eq!(child.stat("/", "/mnt", true).unwrap().dev, 3);
    child.umount("/mnt").unwrap();
}

#[test]
fn historical_fd_survives_mount_namespace_drop_without_leak() {
    use super::{Filesystem, fs_instance_key};
    let parent = Vfs::new(tmpfs(1));
    let child = parent.clone_namespace();
    let namespace = Arc::downgrade(child.namespace());
    let core = Arc::downgrade(child.namespace().core());
    let fs: Arc<dyn Filesystem> = tmpfs(2);
    let fs_ref = Arc::downgrade(&fs);
    let fs_key = fs_instance_key(&fs);
    child.mount("/tmp", fs.clone()).unwrap();
    let file = child
        .open("/", "/tmp/data", OpenFlags::CREAT | OpenFlags::RDWR, 0o644)
        .unwrap();
    let ino = file.ino();
    file.write(b"kept").unwrap();
    child.unlink("/", "/tmp/data").unwrap();
    assert_eq!(child.umount("/tmp"), Err(FsError::Busy));

    drop(child);
    drop(parent);
    assert!(namespace.upgrade().is_none());
    assert_eq!(
        core.upgrade().unwrap().active_fs_mounts.lock().get(&fs_key),
        Some(&1)
    );
    assert_eq!(file.seek(SeekFrom::Start(0)).unwrap(), 0);
    let mut data = [0; 4];
    assert_eq!(file.read(&mut data).unwrap(), 4);
    assert_eq!(&data, b"kept");
    assert_eq!(file.write(b"!").unwrap(), 1);
    assert_eq!(file.stat().unwrap().size, 5);

    let core = core.upgrade().unwrap();
    drop(file);
    assert!(core.active_fs_mounts.lock().is_empty());
    assert!(core.open_inodes.lock().is_empty());
    assert_eq!(fs.stat(ino), Err(FsError::NotFound));
    drop(fs);
    assert!(fs_ref.upgrade().is_none());
}

#[test]
fn mount_identity_tracks_inode_across_stacked_mounts_and_dotdot() {
    let vfs = Vfs::new(tmpfs(1));
    for path in ["/tree", "/tree/mnt", "/tree/other"] {
        vfs.mkdir("/", path, 0o755).unwrap();
    }
    vfs.mount("/tree/mnt", tmpfs(2)).unwrap();
    vfs.mkdir("/", "/tree/mnt/nest", 0o755).unwrap();
    vfs.mkdir("/", "/tree/mnt/nest/child", 0o755).unwrap();
    vfs.mount("/tree/mnt/nest/child", tmpfs(3)).unwrap();
    vfs.mount("/tree/mnt", tmpfs(4)).unwrap();
    let cloned = vfs.clone_namespace();
    assert_eq!(vfs.stat("/", "/tree/mnt", true).unwrap().dev, 4);
    assert_eq!(cloned.stat("/", "/tree/mnt", true).unwrap().dev, 4);
    cloned.umount("/tree/mnt").unwrap();
    assert_eq!(
        cloned.stat("/", "/tree/mnt/nest/child", true).unwrap().dev,
        3
    );
    assert_eq!(vfs.stat("/", "/tree/mnt", true).unwrap().dev, 4);
    assert_eq!(
        vfs.stat("/", "/tree/mnt/..", true).unwrap().ino,
        vfs.stat("/", "/tree", true).unwrap().ino
    );
    vfs.umount("/tree/mnt").unwrap();
    assert_eq!(vfs.stat("/", "/tree/mnt", true).unwrap().dev, 2);
    assert_eq!(
        vfs.stat("/", "/tree/mnt/nest/child/..", true),
        vfs.stat("/", "/tree/mnt/nest", true)
    );
    let cwd = vfs
        .open("/", "/tree/mnt/nest/child", OpenFlags::DIRECTORY, 0)
        .unwrap();
    assert_eq!(
        cwd.directory_path(vfs.namespace()).unwrap(),
        "/tree/mnt/nest/child"
    );
    assert_eq!(vfs.umount("/tree/mnt"), Err(FsError::Busy));

    vfs.rename("/tree", "other", "renamed").unwrap();
    vfs.symlink("/", "/tree/mnt", "/alias").unwrap();
    assert_eq!(vfs.rename("/alias", "nest", "new"), Err(FsError::Busy));
    assert_eq!(vfs.rmdir("/alias", "nest"), Err(FsError::Busy));
    assert_eq!(vfs.rename("/", "/tree", "/moved"), Err(FsError::Busy));
    assert_eq!(vfs.unlink("/alias/nest", "child"), Err(FsError::Busy));
    drop(cwd);
    vfs.umount("/tree/mnt/nest/child").unwrap();
    vfs.umount("/tree/mnt").unwrap();
    vfs.rename("/", "/tree", "/moved").unwrap();
}

#[test]
fn rebind_cwd_moves_busy_ref_to_cloned_namespace() {
    use super::{Filesystem, fs_instance_key};
    let parent = Vfs::new(tmpfs(1));
    let disk = Ext4Fs::format(VecDisk(vec![0u8; 32 * 1024 * 1024])).unwrap();
    let fs = Arc::new(Ext4Filesystem::new(Ext4Fs::mount(disk).unwrap()));
    let backend: Arc<dyn Filesystem> = fs.clone();
    let fs_key = fs_instance_key(&backend);
    parent.mkdir("/", "/mnt", 0o755).unwrap();
    parent.mount("/mnt", backend).unwrap();
    let cwd = parent.open("/", "/mnt", OpenFlags::DIRECTORY, 0).unwrap();
    let child = parent.clone_namespace();
    assert_eq!(
        cwd.directory_path(child.namespace()).unwrap(),
        "(unreachable)/mnt"
    );
    let child_cwd = child.namespace().rebind_cwd(parent.namespace(), &cwd);
    assert_eq!(child_cwd.directory_path(child.namespace()).unwrap(), "/mnt");
    assert_ne!(cwd.mount_identity().0, child_cwd.mount_identity().0);
    let core = parent.namespace().core();
    assert_eq!(core.active_fs_mounts.lock().get(&fs_key), Some(&2));

    assert_eq!(parent.umount("/mnt"), Err(FsError::Busy));
    drop(cwd);
    parent.umount("/mnt").unwrap();
    assert_eq!(core.active_fs_mounts.lock().get(&fs_key), Some(&1));
    assert_eq!(child.umount("/mnt"), Err(FsError::Busy));
    child.mkdir("/mnt", "still_mounted", 0o755).unwrap();

    drop(child_cwd);
    child.umount("/mnt").unwrap();
    assert!(!core.active_fs_mounts.lock().contains_key(&fs_key));
    assert!(fs.unmount().is_err(), "后端已完成最终卸载");
}

#[test]
fn mount_read_only_flag_applies_to_one_mount_of_shared_backend() {
    use super::FileTime;
    let vfs = Vfs::new(tmpfs(1));
    let fs = tmpfs(2);
    vfs.mkdir("/", "/ro", 0o755).unwrap();
    vfs.mount("/rw", fs.clone()).unwrap();
    vfs.mount_existing_with_read_only("/", "/ro", None, true, || Ok(fs))
        .unwrap();
    let file = vfs
        .open("/", "/rw/data", OpenFlags::CREAT | OpenFlags::RDWR, 0o644)
        .unwrap();
    file.write(b"data").unwrap();
    let ro = vfs.open("/", "/ro/data", OpenFlags::RDONLY, 0).unwrap();
    assert!(ro.is_read_only());
    assert!(ro.stats().unwrap().read_only);
    assert!(!file.is_read_only());
    assert_eq!(
        vfs.open("/", "/ro/data", OpenFlags::WRONLY | OpenFlags::TRUNC, 0)
            .err(),
        Some(FsError::ReadOnly)
    );
    assert_eq!(vfs.mkdir("/", "/ro/dir", 0o755), Err(FsError::ReadOnly));
    assert_eq!(vfs.unlink("/", "/ro/data"), Err(FsError::ReadOnly));
    assert_eq!(
        vfs.rename("/", "/ro/data", "/ro/moved"),
        Err(FsError::ReadOnly)
    );
    assert_eq!(ro.set_mode(0o600), Err(FsError::ReadOnly));
    assert_eq!(ro.set_owner(Some(1), None), Err(FsError::ReadOnly));
    assert_eq!(ro.set_times([FileTime::Now; 2]), Err(FsError::ReadOnly));
    assert_eq!(ro.stat().unwrap().size, 4);
}

#[test]
fn bind_directory_and_single_file_share_inodes() {
    let vfs = Vfs::new(tmpfs(1));
    for path in ["/source", "/target", "/target/dir"] {
        vfs.mkdir("/", path, 0o755).unwrap();
    }
    let source = vfs
        .open(
            "/",
            "/source/file",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o755,
        )
        .unwrap();
    source.write(b"data").unwrap();
    let target = vfs
        .open(
            "/",
            "/target/file",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0o600,
        )
        .unwrap();
    let original = target.stat().unwrap();
    drop(target);

    for (src, dst) in [("/source", "/target/file"), ("/source/file", "/target/dir")] {
        assert_eq!(
            vfs.bind_mount("/", src, dst, false),
            Err(FsError::NotADirectory)
        );
    }
    assert_eq!(
        vfs.bind_mount("/", "/source", "/", false),
        Err(FsError::InvalidInput)
    );
    vfs.bind_mount("/", "/source", "/target/dir", false)
        .unwrap();
    vfs.bind_mount("/", "/source/file", "/target/file", false)
        .unwrap();
    assert_eq!(vfs.canonical("/", "/target/dir/..").unwrap(), "/target");
    for path in ["/target/dir/file", "/target/file"] {
        assert_eq!(vfs.stat("/", path, false).unwrap(), source.stat().unwrap());
        let alias = vfs.open("/", path, OpenFlags::RDWR, 0).unwrap();
        assert_eq!(alias.identity(), source.identity());
        assert_ne!(alias.mount_identity(), source.mount_identity());
        assert_eq!(alias.write_at(0, b"D"), Ok(1));
    }
    let mut data = [0; 4];
    assert_eq!(source.read_at(0, &mut data), Ok(4));
    assert_eq!(&data, b"Data");
    for path in ["/target/file/", "/target/file/child"] {
        assert_eq!(vfs.stat("/", path, false), Err(FsError::NotADirectory));
    }
    vfs.unlink("/", "/source/file").unwrap();
    drop(source);
    let alias = vfs.open("/", "/target/file", OpenFlags::RDONLY, 0).unwrap();
    assert_eq!(alias.read(&mut data), Ok(4));
    assert_eq!(&data, b"Data");
    drop(alias);
    vfs.umount_existing("/", "/target/file", true).unwrap();
    assert_eq!(vfs.stat("/", "/target/file", false).unwrap(), original);
}

#[test]
fn recursive_bind_copies_only_subtree_mounts_and_preserves_local_flags() {
    let vfs = Vfs::new(tmpfs(1));
    for path in ["/src", "/src/child", "/copy", "/plain", "/outside"] {
        vfs.mkdir("/", path, 0o755).unwrap();
    }
    let source = vfs
        .open("/", "/src/file", OpenFlags::CREAT | OpenFlags::RDWR, 0o755)
        .unwrap();
    vfs.open("/", "/src/file-mount", OpenFlags::CREAT, 0o644)
        .unwrap();
    vfs.bind_mount("/", "/src/file", "/src/file-mount", false)
        .unwrap();
    vfs.mount_existing_with("/", "/src/child", Some(9), || Ok(tmpfs(2)))
        .unwrap();
    vfs.mount_existing_with("/", "/src/child", None, || Ok(tmpfs(3)))
        .unwrap();
    vfs.mount("/src/child/nested", tmpfs(4)).unwrap();
    vfs.mount("/outside", tmpfs(5)).unwrap();

    vfs.bind_mount("/", "/src", "/plain", false).unwrap();
    assert_eq!(vfs.stat("/", "/plain/child", true).unwrap().dev, 1);
    vfs.bind_mount("/", "/src", "/copy", true).unwrap();
    assert_eq!(vfs.stat("/", "/copy/child/nested", true).unwrap().dev, 4);
    assert_eq!(
        vfs.stat("/", "/copy/file-mount", false).unwrap(),
        source.stat().unwrap()
    );
    assert_eq!(vfs.stat("/", "/copy/outside", true), Err(FsError::NotFound));
    assert!(vfs.mounts_text().contains(" /copy/child/nested "));
    vfs.umount_existing("/", "/copy/child/nested", false)
        .unwrap();
    vfs.umount_existing("/", "/copy/child", false).unwrap();
    assert_eq!(vfs.stat("/", "/copy/child", true).unwrap().dev, 2);
    assert_eq!(vfs.stat("/", "/src/child", true).unwrap().dev, 3);

    let writable = vfs.open("/", "/copy/file", OpenFlags::WRONLY, 0).unwrap();
    assert_eq!(
        vfs.remount_mount_flags("/", "/copy", true),
        Err(FsError::Busy)
    );
    drop(writable);
    let child = vfs.clone_namespace();
    vfs.remount_mount_flags("/", "/copy", true).unwrap();
    assert_eq!(
        vfs.remount_mount_flags("/", "/copy/file", true),
        Err(FsError::InvalidInput)
    );
    assert_eq!(
        vfs.mkdir("/", "/copy/denied", 0o755),
        Err(FsError::ReadOnly)
    );
    assert!(vfs.mkdir("/", "/src/allowed", 0o755).is_ok());
    assert!(child.mkdir("/", "/copy/allowed-in-child", 0o755).is_ok());
    vfs.remount_mount_flags("/", "/copy/file-mount", true)
        .unwrap();
    assert_eq!(
        vfs.open("/", "/copy/file-mount", OpenFlags::WRONLY, 0)
            .err(),
        Some(FsError::ReadOnly)
    );
    vfs.remount_mount_flags("/", "/copy", false).unwrap();
    assert!(vfs.mkdir("/", "/copy/allowed-again", 0o755).is_ok());
}

#[test]
fn last_ext4_bind_reaps_unlinked_root_and_releases_device() {
    let vfs = Vfs::new(tmpfs(1));
    for path in ["/disk", "/other"] {
        vfs.mkdir("/", path, 0o755).unwrap();
    }
    let disk = Ext4Fs::format(VecDisk(vec![0u8; 32 * 1024 * 1024])).unwrap();
    let fs = Arc::new(Ext4Filesystem::new(Ext4Fs::mount(disk).unwrap()));
    vfs.mount_existing_with("/", "/disk", Some(7), || Ok(fs.clone()))
        .unwrap();
    for path in ["/disk/file", "/bind"] {
        vfs.open("/", path, OpenFlags::CREAT, 0o644).unwrap();
    }
    vfs.bind_mount("/", "/disk/file", "/bind", false).unwrap();
    vfs.unlink("/", "/disk/file").unwrap();
    vfs.umount_existing("/", "/disk", false).unwrap();
    assert_eq!(
        vfs.mount_existing_with("/", "/other", Some(7), || Ok(tmpfs(3))),
        Err(FsError::Busy.to_errno()),
    );
    vfs.umount_existing("/", "/bind", false).unwrap();
    assert!(vfs.ns.core.open_inodes.lock().is_empty());
    assert!(fs.unmount().is_err(), "Ext4 已完成最终卸载");
    vfs.mount_existing_with("/", "/other", Some(7), || Ok(tmpfs(3)))
        .unwrap();
}

#[test]
fn old_namespace_dirfds_keep_mount_identity_after_unmount() {
    let origin = Vfs::new(tmpfs(1));
    for path in ["/mnt", "/sibling"] {
        origin.mkdir("/", path, 0o755).unwrap();
    }
    origin.mount("/mnt", tmpfs(2)).unwrap();
    origin.mount("/sibling", tmpfs(3)).unwrap();
    origin.mkdir("/sibling", "marker", 0o755).unwrap();
    origin.mkdir("/mnt", "sub", 0o755).unwrap();
    origin
        .symlink("/mnt", "/sibling/marker", "absolute")
        .unwrap();

    let dir = origin.open("/", "/mnt", OpenFlags::DIRECTORY, 0).unwrap();
    let sub = origin
        .open("/", "/mnt/sub", OpenFlags::PATH | OpenFlags::DIRECTORY, 0)
        .unwrap();
    let child = origin.clone_namespace();
    child
        .open(&dir, "a", OpenFlags::CREAT | OpenFlags::WRONLY, 0o644)
        .unwrap();
    assert_eq!(child.stat("/", "/a", true), Err(FsError::NotFound));
    assert_eq!(
        child.rename_at(&dir, "a", "/", "/mnt/a2", false),
        Err(FsError::CrossDevice)
    );
    child.rename_at(&dir, "a", &sub, "a2", false).unwrap();
    assert_eq!(
        sub.directory_path(child.namespace()).unwrap(),
        "(unreachable)/mnt/sub"
    );
    assert_eq!(
        child.remount_mount_flags(&dir, ".", true),
        Err(FsError::InvalidInput)
    );

    child.umount("/mnt").unwrap();
    child.umount("/sibling").unwrap();
    assert!(child.open(&sub, "a2", OpenFlags::RDONLY, 0).is_ok());
    child.unlink(&sub, "a2").unwrap();
    assert_eq!(origin.stat("/mnt/sub", "a2", true), Err(FsError::NotFound));
    assert!(child.stat(&dir, "../sibling/marker", true).is_ok());
    assert_eq!(child.stat(&dir, "absolute", true), Err(FsError::NotFound));

    drop(origin);
    assert_eq!(
        dir.directory_path(child.namespace()).unwrap(),
        "(unreachable)/"
    );
    assert_eq!(
        sub.directory_path(child.namespace()).unwrap(),
        "(unreachable)/sub"
    );
    assert_eq!(
        child.stat(&dir, "../sibling/marker", true),
        Err(FsError::NotFound)
    );
    child.mkdir(&sub, "../still_here", 0o755).unwrap();
    assert!(child.stat(&dir, "still_here", true).is_ok());
}

#[test]
fn dirfd_starts_below_an_overmount() {
    let vfs = Vfs::new(tmpfs(1));
    vfs.mkdir("/", "/mnt", 0o755).unwrap();
    vfs.mkdir("/mnt", "under", 0o755).unwrap();
    let dir = vfs.open("/", "/mnt", OpenFlags::DIRECTORY, 0).unwrap();
    vfs.mount("/mnt", tmpfs(2)).unwrap();
    vfs.mkdir("/mnt", "over", 0o755).unwrap();
    assert!(vfs.stat(&dir, "under", true).is_ok());
    assert_eq!(vfs.stat(&dir, "over", true), Err(FsError::NotFound));
    assert!(vfs.stat(&dir, "/mnt/over", true).is_ok());
}

#[test]
fn read_only_devfs_bind_allows_device_io_but_rejects_metadata_changes() {
    use super::FileTime;
    let vfs = Vfs::new(tmpfs(1));
    vfs.mount("/dev", Arc::new(DevFs::new(Arc::new(NullConsole))))
        .unwrap();
    vfs.mkdir("/", "/ro_dev", 0o755).unwrap();
    vfs.bind_mount("/", "/dev", "/ro_dev", false).unwrap();
    vfs.remount_mount_flags("/", "/ro_dev", true).unwrap();

    for path in ["/ro_dev/null", "/ro_dev/console"] {
        let writer = vfs.open("/", path, OpenFlags::WRONLY, 0).unwrap();
        assert_eq!(writer.write(b"abc"), Ok(3));
        let node = vfs
            .open("/", path, OpenFlags::RDWR | OpenFlags::TRUNC, 0)
            .unwrap();
        assert_eq!(node.write_at(0, b"abc"), Ok(3));
        assert_eq!(node.set_mode(0o600), Err(FsError::ReadOnly));
        assert_eq!(node.set_owner(Some(1), None), Err(FsError::ReadOnly));
        assert_eq!(node.set_times([FileTime::Now; 2]), Err(FsError::ReadOnly));
        assert_eq!(node.truncate(0), Err(FsError::ReadOnly));
        assert_eq!(vfs.unlink("/", path), Err(FsError::ReadOnly));
    }
}

#[test]
fn nosuid_flags_follow_mounts_and_change_only_on_the_remounted_view() {
    let vfs = Vfs::new(tmpfs(1));
    for path in ["/source", "/bind"] {
        vfs.mkdir("/", path, 0o755).unwrap();
    }
    vfs.mount_existing_with_flags("/", "/source", None, false, true, || Ok(tmpfs(2)))
        .unwrap();
    vfs.bind_mount("/", "/source", "/bind", false).unwrap();
    let child = vfs.clone_namespace();
    let bound = vfs.open("/", "/bind", OpenFlags::PATH, 0).unwrap();
    assert!(bound.is_nosuid());
    assert!(bound.stats().unwrap().nosuid);
    assert!(vfs.mounts_text().contains(" /bind tmpfs rw,nosuid 0 0\n"));

    vfs.remount_mount_flags("/", "/bind", true).unwrap();
    assert!(vfs.mounts_text().contains(" /bind tmpfs ro,nosuid 0 0\n"));
    vfs.remount_mount_flags_with_nosuid("/", "/bind", true, false)
        .unwrap();
    assert!(!bound.is_nosuid());
    let stats = bound.stats().unwrap();
    assert!(stats.read_only);
    assert!(!stats.nosuid);
    assert!(vfs.mounts_text().contains(" /bind tmpfs ro 0 0\n"));
    assert!(vfs.mounts_text().contains(" /source tmpfs rw,nosuid 0 0\n"));
    assert!(child.mounts_text().contains(" /bind tmpfs rw,nosuid 0 0\n"));
}

#[test]
fn proc_formats_task_status_and_stat() {
    use super::{ProcFs, ProcStateProvider, ProcTaskStatus};
    use alloc::string::String;

    struct Provider;

    impl ProcStateProvider for Provider {
        fn mounts_text(&self) -> String {
            String::new()
        }

        fn memory_kib(&self) -> (u64, u64) {
            (0, 0)
        }

        fn self_status(&self) -> Option<ProcTaskStatus> {
            self.pid_status(42)
        }

        fn pid_exists(&self, pid: u64) -> bool {
            matches!(pid, 42 | 43)
        }

        fn pid_status(&self, pid: u64) -> Option<ProcTaskStatus> {
            (pid == 42).then(|| ProcTaskStatus {
                name: "worker".into(),
                state: "S (sleeping)",
                tgid: pid,
                pid,
                ppid: 3,
                uid: [10, 11, 12, 11],
                gid: [20, 21, 22, 21],
                groups: Arc::from([100, 200, 200]),
                vm_lck_kib: 12,
                threads: 2,
            })
        }
    }

    let vfs = Vfs::new(tmpfs(1));
    vfs.mount("/proc", Arc::new(ProcFs::new(Arc::new(Provider))))
        .unwrap();
    let read = |path| {
        let file = vfs.open("/", path, OpenFlags::RDONLY, 0).unwrap();
        let mut text = [0; 256];
        let len = file.read(&mut text).unwrap();
        String::from_utf8(text[..len].to_vec()).unwrap()
    };
    let expected = concat!(
        "Name:\tworker\nState:\tS (sleeping)\nTgid:\t42\nPid:\t42\nPPid:\t3\n",
        "Uid:\t10\t11\t12\t11\nGid:\t20\t21\t22\t21\nGroups:\t100 200 200 \nVmLck:\t12 kB\nThreads:\t2\n",
    );
    assert_eq!(read("/proc/self/status"), expected);
    assert_eq!(read("/proc/42/status"), expected);
    assert!(read("/proc/43/status").contains("\nGroups:\t \n"));
    assert!(read("/proc/self/stat").starts_with("42 (worker) S 3 "));
    assert!(read("/proc/42/stat").starts_with("42 (worker) S 3 "));
}

#[test]
fn proc_exposes_sys_constants_maps_and_fd_symlinks() {
    use super::{ProcFs, ProcStateProvider};
    use alloc::{string::String, vec};

    struct Provider;

    impl ProcStateProvider for Provider {
        fn mounts_text(&self) -> String {
            String::new()
        }

        fn memory_kib(&self) -> (u64, u64) {
            (0, 0)
        }

        fn pid_exists(&self, pid: u64) -> bool {
            matches!(pid, 42 | 43)
        }

        fn pid_maps(&self, pid: Option<u64>) -> Result<String, FsError> {
            match pid {
                None | Some(42) => Ok("000000020000-000000021000 r-xp 00000000 00:00 0\n".into()),
                Some(43) => Err(FsError::PermissionDenied),
                _ => Err(FsError::NotFound),
            }
        }

        fn pid_fds(&self, pid: Option<u64>) -> Result<alloc::vec::Vec<usize>, FsError> {
            match pid {
                None | Some(42) => Ok(vec![0, 3]),
                Some(43) => Err(FsError::PermissionDenied),
                _ => Err(FsError::NotFound),
            }
        }

        fn pid_fd_mode(&self, pid: Option<u64>, fd: usize) -> Option<u16> {
            match (pid, fd) {
                (None | Some(42) | Some(43), 0 | 3) => Some(0o120700),
                _ => None,
            }
        }

        fn pid_fd_target(&self, pid: Option<u64>, fd: usize) -> Result<String, FsError> {
            match (pid, fd) {
                (None | Some(42), 0) => Ok("/dev/console".into()),
                (None | Some(42), 3) => Ok("anon_inode:[eventfd]".into()),
                (Some(43), _) => Err(FsError::PermissionDenied),
                _ => Err(FsError::NotFound),
            }
        }

        fn check_pid_ptrace_read(&self, pid: Option<u64>) -> Result<(), FsError> {
            match pid {
                None | Some(42) => Ok(()),
                Some(43) => Err(FsError::PermissionDenied),
                _ => Err(FsError::NotFound),
            }
        }

        fn pid_fd_owner(&self, pid: Option<u64>) -> Option<(u32, u32)> {
            match pid {
                None | Some(42) => Some((1000, 1000)),
                Some(43) => Some((0, 0)),
                _ => None,
            }
        }
    }

    let vfs = Vfs::new(tmpfs(1));
    vfs.mount("/proc", Arc::new(ProcFs::new(Arc::new(Provider))))
        .unwrap();
    let read = |path, creds: &FsCreds| {
        let file = vfs.open_as("/", path, OpenFlags::RDONLY, 0, creds).unwrap();
        let mut text = [0; 256];
        let len = file.read(&mut text).unwrap();
        String::from_utf8(text[..len].to_vec()).unwrap()
    };

    let root = FsCreds::root();
    let user = fs_creds(1000, 1000, &[]);

    assert_eq!(read("/proc/sys/kernel/tainted", &root), "0\n");
    assert_eq!(read("/proc/sys/kernel/shmmax", &root), "67108864\n");
    assert_eq!(read("/proc/sys/kernel/shmall", &root), "16384\n");
    assert_eq!(read("/proc/sys/kernel/shmmni", &root), "4096\n");
    assert_eq!(read("/proc/sys/fs/pipe-max-size", &root), "1048576\n");
    assert_eq!(
        vfs.open_as("/", "/proc/sys/kernel/tainted", OpenFlags::WRONLY, 0, &root)
            .err(),
        Some(FsError::ReadOnly)
    );

    assert!(read("/proc/self/maps", &user).contains("r-xp"));
    assert!(read("/proc/42/maps", &user).contains("r-xp"));
    let maps43 = vfs.stat_as("/", "/proc/43/maps", true, &user).unwrap();
    assert_eq!(maps43.size, 0);
    assert_eq!(maps43.mode, 0o100444);
    assert!(
        vfs.open_as("/", "/proc/43/maps", OpenFlags::PATH, 0, &user)
            .is_ok()
    );
    assert_eq!(
        vfs.open_as("/", "/proc/43/maps", OpenFlags::RDONLY, 0, &user)
            .err(),
        Some(FsError::PermissionDenied)
    );

    let fd_dir = vfs
        .open_as(
            "/",
            "/proc/42/fd",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
            &user,
        )
        .unwrap();
    let names: alloc::vec::Vec<String> = fd_dir
        .read_dir()
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert!(names.contains(&String::from("0")));
    assert!(names.contains(&String::from("3")));
    assert_eq!(
        vfs.readlink_as("/", "/proc/42/fd/0", &user).unwrap(),
        "/dev/console"
    );
    assert_eq!(
        vfs.readlink_as("/", "/proc/42/fd/3", &user).unwrap(),
        "anon_inode:[eventfd]"
    );
    // 非规范数字路径名必须返回 NotFound。
    assert_eq!(
        vfs.readlink_as("/", "/proc/042/fd/0", &user).err(),
        Some(FsError::NotFound)
    );
    assert_eq!(
        vfs.readlink_as("/", "/proc/42/fd/00", &user).err(),
        Some(FsError::NotFound)
    );
    assert_eq!(
        vfs.readlink_as("/", "/proc/42/fd/+0", &user).err(),
        Some(FsError::NotFound)
    );
    // 跨用户访问受 0500 DAC 与 ptrace-read 共同保护。
    assert_eq!(
        vfs.open_as(
            "/",
            "/proc/43/fd",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
            &user
        )
        .err(),
        Some(FsError::PermissionDenied)
    );
    assert_eq!(
        vfs.readlink_as("/", "/proc/43/fd/0", &user).err(),
        Some(FsError::PermissionDenied)
    );
}

fn fs_creds(uid: u32, gid: u32, groups: &[u32]) -> FsCreds {
    FsCreds {
        uid,
        gid,
        groups: Arc::from(groups),
    }
}

#[test]
fn dac_selects_one_permission_triad_and_checks_directory_search() {
    let vfs = Vfs::new(tmpfs(1));
    let owner = fs_creds(100, 500, &[]);
    let member = fs_creds(200, 600, &[500]);
    let primary_member = fs_creds(200, 500, &[]);
    let other = fs_creds(300, 600, &[]);
    let denied = FsError::PermissionDenied;

    vfs.mkdir("/", "/dir", 0o070).unwrap();
    vfs.init_owner("/", "/dir", true, 100, 500).unwrap();
    vfs.open("/", "/dir/file", OpenFlags::CREAT, 0o076).unwrap();
    vfs.init_owner("/", "/dir/file", true, 100, 500).unwrap();
    vfs.symlink("/", "/dir/file", "/link").unwrap();

    let file = vfs.stat("/", "/dir/file", true).unwrap();
    let full_access = MAY_READ | MAY_WRITE | MAY_EXEC;
    assert_eq!(owner.check_access(&file, 0), Ok(()));
    for mask in [MAY_READ, MAY_WRITE, MAY_EXEC] {
        assert_eq!(owner.check_access(&file, mask), Err(denied));
    }
    assert_eq!(member.check_access(&file, full_access), Ok(()));
    assert_eq!(primary_member.check_access(&file, full_access), Ok(()));
    assert_eq!(other.check_access(&file, MAY_READ | MAY_WRITE), Ok(()));
    assert_eq!(other.check_access(&file, MAY_EXEC), Err(denied));

    assert!(vfs.stat_as("/", "/dir", true, &owner).is_ok());
    assert_eq!(vfs.read_dir_as("/", "/dir", &owner).err(), Some(denied));
    assert!(vfs.read_dir_as("/", "/dir", &member).is_ok());
    for path in ["/dir/file", "/dir/.", "/dir/..", "/link"] {
        assert_eq!(vfs.stat_as("/", path, true, &owner), Err(denied), "{path}");
        assert!(vfs.stat_as("/", path, true, &member).is_ok(), "{path}");
    }
    let dirfd = vfs.open("/", "/dir", OpenFlags::PATH, 0).unwrap();
    assert_eq!(vfs.stat_as(&dirfd, "file", true, &owner), Err(denied));
    for path in ["/dir/file/.", "/dir/file/..", "/dir/file/child"] {
        assert_eq!(
            vfs.stat_as("/", path, true, &member),
            Err(FsError::NotADirectory),
            "{path}"
        );
    }

    vfs.set_mode("/", "/dir", true, 0).unwrap();
    vfs.set_mode("/", "/dir/file", true, 0o644).unwrap();
    let root = FsCreds::default();
    let dir = vfs.stat("/", "/dir", true).unwrap();
    assert_eq!(root.check_access(&dir, full_access), Ok(()));
    assert!(vfs.read_dir_as("/", "/dir", &root).is_ok());
    assert!(vfs.mkdir_as("/", "/dir/child", 0o700, &root).is_ok());
    assert!(vfs.stat_as("/", "/dir/file", true, &root).is_ok());
    assert_eq!(
        vfs.open_exec_as("/", "/dir/file", &root).err(),
        Some(denied)
    );
}

#[test]
fn execute_only_files_and_directories_need_no_read_access() {
    let vfs = Vfs::new(tmpfs(1));
    let user = fs_creds(100, 100, &[]);
    let denied = FsError::PermissionDenied;
    vfs.mkdir("/", "/search", 0o111).unwrap();
    let file = vfs
        .open(
            "/",
            "/search/program",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0o111,
        )
        .unwrap();
    file.write(b"program").unwrap();
    let exe = vfs.open_exec_as("/", "/search/program", &user).unwrap();
    let mut bytes = [0; 7];
    assert_eq!(exe.read(&mut bytes).unwrap(), bytes.len());
    assert_eq!(&bytes, b"program");
    assert_eq!(
        vfs.open_as("/", "/search/program", OpenFlags::RDONLY, 0, &user)
            .err(),
        Some(denied)
    );
    assert_eq!(vfs.open_exec_as("/", "/search", &user).err(), Some(denied));

    let dir = vfs
        .open_as(
            "/",
            "/search",
            OpenFlags::PATH | OpenFlags::DIRECTORY,
            0,
            &user,
        )
        .unwrap();
    let meta = dir.stat().unwrap();
    assert_eq!(user.check_access(&meta, MAY_EXEC), Ok(()));
    assert_eq!(
        vfs.open_as("/", "/search", OpenFlags::DIRECTORY, 0, &user)
            .err(),
        Some(denied)
    );
    vfs.set_mode("/", "/search", true, 0o666).unwrap();
    let meta = dir.stat().unwrap();
    assert_eq!(user.check_access(&meta, MAY_EXEC), Err(denied));
    assert_eq!(FsCreds::root().check_access(&meta, MAY_EXEC), Ok(()));
}

#[test]
fn sticky_directory_protects_unlink_rmdir_and_both_rename_entries() {
    const DIR_OWNER: u32 = 100;
    const VICTIM_OWNER: u32 = 200;
    for uid in [300, VICTIM_OWNER, DIR_OWNER, 0] {
        let vfs = Vfs::new(tmpfs(1));
        let actor = fs_creds(uid, 0, &[]);
        vfs.mkdir("/", "/sticky", 0o1777).unwrap();
        vfs.init_owner("/", "/sticky", true, DIR_OWNER, 0).unwrap();
        vfs.mkdir("/", "/free", 0o777).unwrap();
        vfs.mkdir("/", "/sticky/dir", 0o777).unwrap();
        vfs.init_owner("/", "/sticky/dir", true, VICTIM_OWNER, 0)
            .unwrap();
        for path in ["/sticky/unlink", "/sticky/source", "/sticky/dest"] {
            vfs.open("/", path, OpenFlags::CREAT, 0o666).unwrap();
            vfs.init_owner("/", path, true, VICTIM_OWNER, 0).unwrap();
        }
        vfs.open_as("/", "/free/source", OpenFlags::CREAT, 0o666, &actor)
            .unwrap();

        let expected = if uid == 300 {
            Err(FsError::NotPermitted)
        } else {
            Ok(())
        };
        assert_eq!(
            vfs.unlink_as("/", "/sticky/unlink", &actor),
            expected,
            "uid {uid}"
        );
        assert_eq!(
            vfs.rmdir_as("/", "/sticky/dir", &actor),
            expected,
            "uid {uid}"
        );
        assert_eq!(
            vfs.rename_at_as("/", "/sticky/source", "/", "/free/moved", false, &actor),
            expected,
            "source, uid {uid}"
        );
        assert_eq!(
            vfs.rename_at_as("/", "/free/source", "/", "/sticky/dest", false, &actor),
            expected,
            "destination, uid {uid}"
        );
        assert_eq!(
            vfs.unlink_as("/", "/sticky/missing", &actor),
            Err(FsError::NotFound)
        );
    }
    assert_eq!(FsError::NotPermitted.to_errno(), 1);
}

#[test]
fn sgid_directory_inherits_group_and_preserves_sgid_for_eligible_creators() {
    let vfs = Vfs::new(tmpfs(1));
    let outside_group = fs_creds(100, 600, &[]);
    let supplementary_member = fs_creds(200, 600, &[500]);
    let primary_member = fs_creds(300, 500, &[]);
    let root = FsCreds::root();
    vfs.mkdir("/", "/shared", 0o2775).unwrap();
    vfs.init_owner("/", "/shared", true, outside_group.uid, 500)
        .unwrap();
    let dir = vfs
        .mkdir_as("/", "/shared/dir", 0o755, &outside_group)
        .unwrap();
    assert_eq!((dir.uid, dir.gid, dir.mode & 0o7777), (100, 500, 0o2755));
    let link = vfs
        .symlink_as("/", "/shared/dir", "/shared/link", &outside_group)
        .unwrap();
    assert_eq!((link.uid, link.gid), (100, 500));

    for (path, creds, expected_mode) in [
        ("/shared/outside", &outside_group, 0o0644),
        ("/shared/supplementary", &supplementary_member, 0o2644),
        ("/shared/primary", &primary_member, 0o2644),
        ("/shared/root", &root, 0o2644),
    ] {
        let file = vfs
            .open_as("/", path, OpenFlags::CREAT | OpenFlags::RDWR, 0o2644, creds)
            .unwrap()
            .stat()
            .unwrap();
        assert_eq!(
            (file.uid, file.gid, file.mode & 0o7777),
            (creds.uid, 500, expected_mode),
            "{path}"
        );
        assert_eq!(vfs.stat("/", path, true), Ok(file));
    }
}

#[test]
fn protected_regular_blocks_foreign_files_only_for_creat_in_world_writable_sticky_dirs() {
    let vfs = Vfs::new(tmpfs(1));
    let owner = fs_creds(100, 500, &[]);
    let caller = fs_creds(200, 500, &[]);
    let foreign = fs_creds(300, 500, &[]);
    let root = FsCreds::root();
    for (dir, mode) in [("/sticky", 0o1777), ("/plain", 0o777), ("/group", 0o1775)] {
        vfs.mkdir("/", dir, mode).unwrap();
        vfs.init_owner("/", dir, true, owner.uid, 500).unwrap();
    }
    for (path, creds) in [
        ("/sticky/foreign", &foreign),
        ("/sticky/own", &caller),
        ("/sticky/dir-owner", &owner),
        ("/plain/foreign", &foreign),
        ("/group/foreign", &foreign),
    ] {
        vfs.open_as("/", path, OpenFlags::CREAT, 0o666, creds)
            .unwrap();
    }
    vfs.symlink("/", "/sticky/foreign", "/foreign-alias")
        .unwrap();
    // A file bind uses the mounted file's owner and the host directory's sticky bits.
    vfs.bind_mount("/", "/plain/foreign", "/sticky/own", false)
        .unwrap();
    let creat = OpenFlags::CREAT;
    for creds in [&caller, &root] {
        for path in ["/sticky/foreign", "/foreign-alias", "/sticky/own"] {
            for access in [OpenFlags::RDONLY, OpenFlags::WRONLY] {
                assert_eq!(
                    vfs.open_as("/", path, creat | access, 0, creds).err(),
                    Some(FsError::PermissionDenied),
                    "{path}, uid {}",
                    creds.uid
                );
            }
            assert_eq!(
                vfs.open_as("/", path, creat | OpenFlags::EXCL, 0, creds)
                    .err(),
                Some(FsError::AlreadyExists)
            );
        }
        for (path, flags) in [
            ("/sticky/foreign", OpenFlags::PATH | creat),
            ("/sticky/foreign", OpenFlags::WRONLY),
            ("/sticky/dir-owner", creat),
            ("/plain/foreign", creat),
            ("/group/foreign", creat),
        ] {
            assert!(vfs.open_as("/", path, flags, 0, creds).is_ok(), "{path}");
        }
    }
    vfs.umount_existing("/", "/sticky/own", false).unwrap();
    assert!(vfs.open_as("/", "/sticky/own", creat, 0, &caller).is_ok());
}

#[test]
fn dac_existing_open_creation_and_directory_moves_check_the_relevant_inode() {
    let vfs = Vfs::new(tmpfs(1));
    let user = fs_creds(100, 100, &[]);
    let denied = FsError::PermissionDenied;

    vfs.mkdir("/", "/readonly", 0o555).unwrap();
    vfs.open("/", "/readonly/writable", OpenFlags::CREAT, 0o666)
        .unwrap();
    vfs.open("/", "/readonly/readable", OpenFlags::CREAT, 0o644)
        .unwrap();
    assert!(
        vfs.open_as(
            "/",
            "/readonly/writable",
            OpenFlags::CREAT | OpenFlags::WRONLY,
            0,
            &user
        )
        .is_ok()
    );
    assert_eq!(
        vfs.open_as("/", "/readonly/new", OpenFlags::CREAT, 0, &user)
            .err(),
        Some(denied)
    );
    assert_eq!(
        vfs.open_as(
            "/",
            "/readonly/readable",
            OpenFlags::RDONLY | OpenFlags::TRUNC,
            0,
            &user
        )
        .err(),
        Some(denied)
    );
    assert_eq!(
        vfs.mkdir_as("/", "/readonly/new", 0o777, &user).err(),
        Some(denied)
    );
    assert_eq!(
        vfs.symlink_as("/", "/readonly/writable", "/readonly/new", &user)
            .err(),
        Some(denied)
    );
    assert_eq!(
        vfs.hard_link_as("/", "/readonly/writable", "/readonly/new", &user)
            .err(),
        Some(denied)
    );
    assert_eq!(vfs.unlink_as("/", "/readonly/writable", &user), Err(denied));

    vfs.mkdir("/", "/old", 0o777).unwrap();
    vfs.mkdir("/", "/new", 0o777).unwrap();
    let file = vfs
        .open_as(
            "/",
            "/old/zero",
            OpenFlags::CREAT | OpenFlags::RDWR,
            0,
            &user,
        )
        .unwrap();
    assert_eq!(file.write(b"ok").unwrap(), 2);
    assert_eq!(
        vfs.open_as("/", "/old/zero", OpenFlags::RDONLY, 0, &user)
            .err(),
        Some(denied)
    );
    vfs.mkdir("/", "/old/child", 0o555).unwrap();
    vfs.rename_as("/", "/old/child", "/old/renamed", &user)
        .unwrap();
    assert_eq!(
        vfs.rename_as("/", "/old/renamed", "/new/child", &user),
        Err(denied)
    );
    vfs.set_mode("/", "/old/renamed", true, 0o777).unwrap();
    vfs.rename_as("/", "/old/renamed", "/new/child", &user)
        .unwrap();
}

#[test]
fn timestamps_obey_owner_and_write_permissions_and_readonly_mounts_win_over_dac() {
    let vfs = Vfs::new(tmpfs(1));
    let user = fs_creds(100, 100, &[]);
    vfs.mkdir("/", "/fs", 0o755).unwrap();
    vfs.mount_existing_with("/", "/fs", None, || Ok(tmpfs(2)))
        .unwrap();
    let file = vfs.open("/", "/fs/file", OpenFlags::CREAT, 0o666).unwrap();
    let now = [FileTime::Now; 2];
    let explicit = [FileTime::Set(1), FileTime::Omit];
    assert_eq!(vfs.set_times_as("/", "/fs/file", true, now, &user), Ok(()));
    assert_eq!(file.set_times_as(now, &user), Ok(()));
    assert_eq!(
        vfs.set_times_as("/", "/fs/file", true, explicit, &user),
        Err(FsError::NotPermitted)
    );
    assert_eq!(
        file.set_times_as(explicit, &user),
        Err(FsError::NotPermitted)
    );
    file.set_mode(0o644).unwrap();
    assert_eq!(
        vfs.set_times_as("/", "/fs/file", true, now, &user),
        Err(FsError::PermissionDenied)
    );
    assert_eq!(
        file.set_times_as(now, &user),
        Err(FsError::PermissionDenied)
    );
    file.init_owner(user.uid, user.gid).unwrap();
    assert_eq!(file.set_times_as(explicit, &user), Ok(()));
    let other = fs_creds(200, 200, &[]);

    vfs.mkdir("/", "/bind", 0o755).unwrap();
    vfs.bind_mount("/", "/fs", "/bind", false).unwrap();
    for (root, path, missing) in [
        ("/bind", "/bind/file", "/bind/new"),
        ("/fs", "/fs/file", "/fs/new"),
    ] {
        vfs.remount_mount_flags("/", root, true).unwrap();
        assert_eq!(
            vfs.open_as("/", path, OpenFlags::WRONLY, 0, &other).err(),
            Some(FsError::ReadOnly)
        );
        assert_eq!(
            vfs.open_as("/", missing, OpenFlags::CREAT, 0, &other).err(),
            Some(FsError::ReadOnly)
        );
        assert_eq!(
            vfs.mkdir_as("/", missing, 0o777, &other).err(),
            Some(FsError::ReadOnly)
        );
        assert_eq!(
            vfs.symlink_as("/", path, missing, &other).err(),
            Some(FsError::ReadOnly)
        );
        assert_eq!(
            vfs.hard_link_as("/", path, missing, &other).err(),
            Some(FsError::ReadOnly)
        );
        assert_eq!(vfs.unlink_as("/", path, &other), Err(FsError::ReadOnly));
        assert_eq!(
            vfs.rename_as("/", path, missing, &other),
            Err(FsError::ReadOnly)
        );
        assert_eq!(
            vfs.set_times_as("/", path, true, explicit, &other),
            Err(FsError::ReadOnly)
        );
    }
    assert_eq!(file.set_times_as(explicit, &other), Err(FsError::ReadOnly));
}

#[test]
fn fat32_fixed_ownership_survives_remount() {
    use crate::block::{ArcBlockDevice, MutexBlockDevice};
    use crate::fs::vfs::Filesystem;

    let disk = Fat32Fs::format(SparseBlockDevice::new(67_072, 8192)).unwrap();
    let disk = ArcBlockDevice(Arc::new(MutexBlockDevice::new(disk, false)));
    let fs = Arc::new(Fat32Filesystem::with_dir_mask(
        Fat32Fs::mount(disk.clone()).unwrap(),
        0,
    ));
    let vfs = Vfs::new(tmpfs(1));
    vfs.mkdir("/", "/fat", 0o755).unwrap();
    vfs.mount("/fat", fs.clone()).unwrap();

    let user = fs_creds(1000, 1000, &[]);
    let file = vfs
        .open_as(
            "/",
            "/fat/new.txt",
            OpenFlags::WRONLY | OpenFlags::CREAT,
            0o644,
            &user,
        )
        .unwrap();
    vfs.mkdir_as("/", "/fat/subdir", 0o755, &user).unwrap();

    let ino = file.stat().unwrap().ino;
    assert_eq!(fs.init_owner(ino, 1000, 1000), Ok(()));
    assert_eq!(fs.set_owner(ino, None, None), Ok(()));
    assert_eq!(fs.set_owner(ino, Some(0), Some(0)), Ok(()));
    for (uid, gid) in [(Some(1000), None), (None, Some(1000))] {
        assert_eq!(fs.set_owner(ino, uid, gid), Err(FsError::NotPermitted));
    }
    let check_owners = || {
        for path in ["/fat/new.txt", "/fat/subdir"] {
            let stat = vfs.stat("/", path, true).unwrap();
            assert_eq!((stat.uid, stat.gid), (0, 0));
        }
    };
    check_owners();
    drop(file);
    vfs.sync_all().unwrap();
    vfs.umount("/fat").unwrap();
    drop(fs);

    let ro = Arc::new(Fat32Filesystem::new(Fat32Fs::mount_readonly(disk).unwrap()));
    vfs.mount("/fat", ro.clone()).unwrap();
    check_owners();
    let ino = vfs.stat("/", "/fat/new.txt", true).unwrap().ino;
    assert_eq!(ro.set_owner(ino, None, None), Err(FsError::ReadOnly));
    assert_eq!(ro.init_owner(ino, 1000, 1000), Err(FsError::ReadOnly));
}

#[test]
fn non_bind_remount_to_read_only_syncs_backend_and_preserves_flags_on_error() {
    use crate::fs::vfs::{DirEntry, Filesystem, FsStats, Metadata, TmpFs};
    use alloc::string::String;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct SyncSpyFs {
        inner: TmpFs,
        syncs: AtomicUsize,
        fail_sync: AtomicBool,
    }

    impl Filesystem for SyncSpyFs {
        fn name(&self) -> &'static str {
            self.inner.name()
        }
        fn root_inode(&self) -> u64 {
            self.inner.root_inode()
        }
        fn stat(&self, ino: u64) -> Result<Metadata, FsError> {
            self.inner.stat(ino)
        }
        fn lookup(&self, dir_ino: u64, name: &str) -> Result<Option<Metadata>, FsError> {
            self.inner.lookup(dir_ino, name)
        }
        fn read_dir(&self, dir_ino: u64) -> Result<Vec<DirEntry>, FsError> {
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
        fn create_file(&self, dir_ino: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
            self.inner.create_file(dir_ino, name, mode)
        }
        fn create_dir(&self, dir_ino: u64, name: &str, mode: u16) -> Result<Metadata, FsError> {
            self.inner.create_dir(dir_ino, name, mode)
        }
        fn create_symlink(
            &self,
            dir_ino: u64,
            name: &str,
            target: &str,
        ) -> Result<Metadata, FsError> {
            self.inner.create_symlink(dir_ino, name, target)
        }
        fn read_symlink(&self, ino: u64) -> Result<String, FsError> {
            self.inner.read_symlink(ino)
        }
        fn hard_link(&self, target: u64, parent: u64, name: &str) -> Result<Metadata, FsError> {
            self.inner.hard_link(target, parent, name)
        }
        fn unlink(&self, dir_ino: u64, name: &str) -> Result<(u64, bool), FsError> {
            self.inner.unlink(dir_ino, name)
        }
        fn rmdir(&self, dir_ino: u64, name: &str) -> Result<(u64, bool), FsError> {
            self.inner.rmdir(dir_ino, name)
        }
        fn reap_unlinked(&self, ino: u64) -> Result<(), FsError> {
            self.inner.reap_unlinked(ino)
        }
        fn rename(
            &self,
            old_dir: u64,
            old_name: &str,
            new_dir: u64,
            new_name: &str,
        ) -> Result<Option<(u64, bool)>, FsError> {
            self.inner.rename(old_dir, old_name, new_dir, new_name)
        }
        fn sync(&self) -> Result<(), FsError> {
            self.syncs.fetch_add(1, Ordering::SeqCst);
            if self.fail_sync.load(Ordering::SeqCst) {
                Err(FsError::Io)
            } else {
                Ok(())
            }
        }
        fn stats(&self) -> Result<FsStats, FsError> {
            self.inner.stats()
        }
    }

    let root = FsCreds::root();
    let fs = Arc::new(SyncSpyFs {
        inner: TmpFs::with_clock(77, Default::default()),
        syncs: AtomicUsize::new(0),
        fail_sync: AtomicBool::new(true),
    });
    let vfs = Vfs::new(tmpfs(1));
    for path in ["/mnt", "/bind"] {
        vfs.mkdir("/", path, 0o755).unwrap();
    }
    vfs.mount("/mnt", fs.clone()).unwrap();
    vfs.bind_mount("/", "/mnt", "/bind", false).unwrap();

    // MS_REMOUNT | MS_BIND 切只读不触发后端 sync，也不影响原挂载点。
    vfs.remount_mount_flags_with_nosuid_as("/", "/bind", true, true, &root)
        .unwrap();
    assert_eq!(fs.syncs.load(Ordering::SeqCst), 0);
    assert!(vfs.stats("/", "/bind").unwrap().read_only);
    assert!(!vfs.stats("/", "/mnt").unwrap().read_only);

    // 非绑定 MS_REMOUNT 从 rw 切 ro 前执行 sync；失败时保持原挂载标志不变。
    assert_eq!(
        vfs.remount_mount_as("/", "/mnt", true, true, &root),
        Err(FsError::Io)
    );
    assert_eq!(fs.syncs.load(Ordering::SeqCst), 1);
    let mnt_stats = vfs.stats("/", "/mnt").unwrap();
    assert!(!mnt_stats.read_only);
    assert!(!mnt_stats.nosuid);

    // sync 成功后切换为 ro,nosuid；已在 ro 状态重复重挂载或切回 rw 不再额外触发切只读 sync。
    fs.fail_sync.store(false, Ordering::SeqCst);
    vfs.remount_mount_as("/", "/mnt", true, true, &root)
        .unwrap();
    assert_eq!(fs.syncs.load(Ordering::SeqCst), 2);
    let mnt_stats = vfs.stats("/", "/mnt").unwrap();
    assert!(mnt_stats.read_only);
    assert!(mnt_stats.nosuid);

    vfs.remount_mount_as("/", "/mnt", true, false, &root)
        .unwrap();
    vfs.remount_mount_as("/", "/mnt", false, false, &root)
        .unwrap();
    assert_eq!(fs.syncs.load(Ordering::SeqCst), 2);
}

/// `/dev/null` 必须报真实的设备号：glibc 的 `daemon()` 会 `fstat` 它并比对
/// `st_rdev == gnu_dev_makedev(1, 3)`，对不上就返回 ENODEV。
#[test]
fn devfs_char_devices_report_real_rdev() {
    let (vfs, root_fs) = make_ext4_vfs();
    vfs.mount("/dev", Arc::new(DevFs::new(Arc::new(NullConsole))))
        .unwrap();
    let null = vfs.stat("/", "/dev/null", false).unwrap();
    assert_eq!(null.kind, crate::fs::NodeKind::CharDevice);
    assert_eq!(null.rdev, (1 << 8) | 3, "/dev/null 应该是 1:3");
    let zero = vfs.stat("/", "/dev/zero", false).unwrap();
    assert_eq!(zero.rdev, (1 << 8) | 5, "/dev/zero 应该是 1:5");
    // 普通文件没有设备号。
    let root = vfs.stat("/", "/", false).unwrap();
    assert_eq!(root.rdev, 0);
    // tty 和 console 共用控制台 I/O，但设备号必须区分开：5:0 与 5:1。
    let tty = vfs.stat("/", "/dev/tty", false).unwrap();
    assert_eq!(tty.rdev, 5 << 8, "/dev/tty 应该是 5:0");
    assert_eq!(null.rdev, (1 << 8) | 3);
    let console = vfs.stat("/", "/dev/console", false).unwrap();
    assert_eq!(console.rdev, (5 << 8) | 1, "/dev/console 应该是 5:1");
    vfs.umount("/dev").unwrap();
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}

/// 同一设备走 stat 和走 statx 必须拿到一致的主次设备号。
#[test]
fn stat_and_statx_agree_on_rdev() {
    use crate::fs::{stat_bytes, statx_bytes};
    let meta = |rdev: u64| crate::fs::Metadata {
        dev: 2,
        ino: 2,
        kind: crate::fs::NodeKind::CharDevice,
        mode: 0o020666,
        rdev,
        uid: 0,
        gid: 0,
        nlink: 1,
        size: 0,
        blocks: 0,
        atime: 0,
        mtime: 0,
        ctime: 0,
    };
    let at = |data: &[u8], offset: usize| {
        u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
    };
    for (name, rdev, major, minor) in [
        ("/dev/null", (1u64 << 8) | 3, 1u32, 3u32),
        ("/dev/tty", 5u64 << 8, 5, 0),
        ("/dev/console", (5u64 << 8) | 1, 5, 1),
        ("块设备槽 0", 2u64 << 8, 2, 0),
        ("块设备槽 3", (2u64 << 8) | 3, 2, 3),
    ] {
        let m = meta(rdev);
        let legacy = stat_bytes(&m);
        assert_eq!(
            u64::from_le_bytes(legacy[32..40].try_into().unwrap()),
            rdev,
            "{name}: st_rdev"
        );
        let extended = statx_bytes(&m);
        assert_eq!(at(&extended, 128), major, "{name}: stx_rdev_major");
        assert_eq!(at(&extended, 132), minor, "{name}: stx_rdev_minor");
    }
}

/// 走真实 DevFs 的 lookup/metadata，核对设备号与 stat/statx 的一致性。
#[test]
fn devfs_device_numbers_come_from_real_lookup() {
    use crate::block::BlockError;
    use crate::fs::{stat_bytes, statx_bytes};

    struct ZeroDev;
    impl crate::block::SharedBlockDevice for ZeroDev {
        fn read_only(&self) -> bool {
            false
        }
        fn block_count(&self) -> u64 {
            8
        }
        fn read_block(&self, _block: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
            buffer.fill(0);
            Ok(())
        }
        fn write_block(&self, _block: u64, _buffer: &[u8]) -> Result<(), BlockError> {
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockError> {
            Ok(())
        }
    }

    let (vfs, root_fs) = make_ext4_vfs();
    let dev_fs = Arc::new(DevFs::with_block_devices(
        Arc::new(NullConsole),
        vec![
            ("vda".into(), Arc::new(ZeroDev)),
            ("vda2".into(), Arc::new(ZeroDev)),
        ],
    ));
    vfs.mount("/dev", dev_fs.clone()).unwrap();

    // loop0：先挂一个空镜像，DevFs 的 lookup 才会认这个名字。
    let backing = vfs
        .open(
            "/",
            "/backing.img",
            OpenFlags::RDWR | OpenFlags::CREAT,
            0o600,
        )
        .unwrap();
    backing.truncate(4096).unwrap();
    {
        let ctl = crate::fs::Filesystem::loop_control(dev_fs.as_ref(), 9).unwrap();
        let nr = ctl.ctl_get_free(|_, _| false).unwrap();
        let loop_dev = ctl.get(nr).unwrap();
        loop_dev
            .configure(
                backing,
                false,
                false,
                "/backing.img",
                &crate::fs::LoopConfig::default(),
            )
            .unwrap();
    }

    let at = |data: &[u8], offset: usize| {
        u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
    };
    for (path, major, minor, mode) in [
        ("/dev/tty", 5u32, 0u32, 0o020666u16),
        ("/dev/console", 5, 1, 0o020620),
        ("/dev/loop-control", 10, 237, 0o020660),
        ("/dev/loop0", 7, 0, 0o060660),
        ("/dev/vda", 254, 0, 0o060660),
        ("/dev/vda2", 254, 1, 0o060660),
    ] {
        let meta = vfs.stat("/", path, false).unwrap();
        assert_eq!(meta.mode, mode, "{path}: 权限");
        let legacy = stat_bytes(&meta);
        let extended = statx_bytes(&meta);
        assert_eq!(at(&extended, 128), major, "{path}: statx 主设备号");
        assert_eq!(at(&extended, 132), minor, "{path}: statx 次设备号");
        let rdev = u64::from_le_bytes(legacy[32..40].try_into().unwrap());
        // stat 的 st_rdev 用的是同一套编码，解码后必须和 statx 一致。
        assert_eq!(crate::fs::dev_major(rdev), major, "{path}: stat 主设备号");
        assert_eq!(crate::fs::dev_minor(rdev), minor, "{path}: stat 次设备号");
    }

    vfs.umount("/dev").unwrap();
    vfs.sync_all().unwrap();
    root_fs.unmount().unwrap();
}
