#![no_std]
#![no_main]

extern crate alloc;

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use alloc::{
    format,
    string::{String, ToString},
    vec,
};
use core::sync::atomic::{AtomicU64, Ordering};
use focos_kernel::block::{
    ArcBlockDevice, BLOCK_SIZE, BlockDevice, BlockError, CachedBlockDevice, CountingBlockDevice,
    DEFAULT_CACHE_BLOCKS, MAX_CACHE_BLOCKS, ReadOnlySharedBlockDevice, SharedBlockDevice,
    SparseBlockDevice, probe_mbr_partition,
};
use focos_kernel::drivers::virtio_blk::VirtIOBlock;
use focos_kernel::fs::{
    DevFs, Ext4Filesystem, Ext4Fs, Fat32Fs, FsClock, FsError, MountNamespace, NullConsole,
    OpenFlags, ProcFs, ProcStateProvider, ProcTaskStatus, SysFs, TmpFs, Vfs, unpack_newc_cpio,
};
use focos_kernel::process;
use focos_kernel::{hal, mm, net, platform};

const ROOTFS_CPIO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/rootfs.cpio"));

static BOOT_TIMEBASE_HZ: AtomicU64 = AtomicU64::new(0);

/// 提供给文件系统层的时间戳回调：优先使用 RTC 实时时间，无 RTC 时退化为单调时钟，保证增量 `make` 语义。
fn kernel_fs_timespec() -> (i64, u32) {
    let ns = process::runtime::realtime_ns().unwrap_or_else(|| {
        let freq = BOOT_TIMEBASE_HZ.load(Ordering::Relaxed);
        if freq == 0 {
            0
        } else {
            let ns = u128::from(hal::read_time()) * 1_000_000_000 / u128::from(freq);
            u64::try_from(ns).unwrap_or(u64::MAX)
        }
    });
    ((ns / 1_000_000_000) as i64, (ns % 1_000_000_000) as u32)
}

#[derive(Default)]
struct KernelConsole {
    pending: spin::Mutex<Option<u8>>,
}

impl focos_kernel::fs::ConsoleIo for KernelConsole {
    fn read_ready(&self) -> bool {
        let mut pending = self.pending.lock();
        if pending.is_none() {
            *pending = hal::console_try_read();
        }
        pending.is_some()
    }

    fn read(&self, buf: &mut [u8]) -> Result<usize, FsError> {
        let mut pending = self.pending.lock();
        let mut n = 0;
        for out in buf.iter_mut() {
            let Some(byte) = pending.take().or_else(hal::console_try_read) else {
                break;
            };
            *out = if byte == b'\r' { b'\n' } else { byte };
            n += 1;
            if *out == b'\n' {
                break;
            }
        }
        if n == 0 && !buf.is_empty() {
            Err(FsError::WouldBlock)
        } else {
            Ok(n)
        }
    }

    fn write(&self, data: &[u8]) -> Result<usize, FsError> {
        hal::console_write_bytes(data);
        Ok(data.len())
    }
}

struct KernelProcProvider {
    mount_ns: Weak<MountNamespace>,
    cmdline: String,
    total_kib: u64,
}

impl ProcStateProvider for KernelProcProvider {
    fn mounts_text(&self) -> String {
        process::runtime::current_mount_namespace(None)
            .or_else(|| self.mount_ns.upgrade())
            .map_or_else(String::new, |ns| Vfs::from_namespace(ns).mounts_text())
    }

    fn pid_mounts_text(&self, pid: u64) -> Option<String> {
        process::runtime::current_mount_namespace(Some(pid))
            .map(|ns| Vfs::from_namespace(ns).mounts_text())
    }

    fn self_status(&self) -> Option<ProcTaskStatus> {
        process::runtime::task_status(None)
    }

    fn pid_status(&self, pid: u64) -> Option<ProcTaskStatus> {
        process::runtime::task_status(Some(pid))
    }

    fn cmdline(&self) -> String {
        self.cmdline.clone()
    }

    fn memory_kib(&self) -> (u64, u64) {
        let free_kib = (mm::available_frames() as u64) * 4;
        (free_kib, self.total_kib)
    }

    fn pid_exists(&self, pid: u64) -> bool {
        usize::try_from(pid).is_ok_and(process::runtime::tgid_exists)
    }

    fn current_pid(&self) -> Option<u64> {
        process::runtime::current_tgid()
    }

    fn pid_maps(&self, pid: Option<u64>) -> Result<String, focos_kernel::fs::FsError> {
        process::runtime::pid_maps(pid)
    }

    fn pid_fds(
        &self,
        pid: Option<u64>,
    ) -> Result<alloc::vec::Vec<usize>, focos_kernel::fs::FsError> {
        process::runtime::pid_fds(pid)
    }

    fn pid_fd_mode(&self, pid: Option<u64>, fd: usize) -> Option<u16> {
        process::runtime::pid_fd_mode(pid, fd)
    }

    fn pid_fd_target(
        &self,
        pid: Option<u64>,
        fd: usize,
    ) -> Result<String, focos_kernel::fs::FsError> {
        process::runtime::pid_fd_target(pid, fd)
    }

    fn pid_fd_magic_target(
        &self,
        pid: Option<u64>,
        fd: usize,
    ) -> Result<Option<focos_kernel::fs::MagicLinkTarget>, focos_kernel::fs::FsError> {
        process::runtime::pid_fd_magic_target(pid, fd)
    }

    fn check_pid_ptrace_read(&self, pid: Option<u64>) -> Result<(), focos_kernel::fs::FsError> {
        process::runtime::check_pid_ptrace_read(pid)
    }

    fn pid_fd_owner(&self, pid: Option<u64>) -> Option<(u32, u32)> {
        process::runtime::pid_fd_owner(pid)
    }

    fn shm_limits(&self) -> (usize, usize, u64) {
        process::runtime::shm_limits()
    }

    fn pipe_max_size(&self) -> usize {
        process::runtime::pipe_max_size()
    }
}

#[cfg(not(target_arch = "riscv64"))]
compile_error!("FocOS currently supports only riscv64; LoongArch is a future milestone");

/// 内核早期启动入口：初始化堆、解析 DTB 动态内存、初始化 O(1) 页帧分配与 Sv39 页表。
#[unsafe(no_mangle)]
extern "C" fn kernel_main(_hart_id: usize, dtb_start: usize) -> ! {
    // SAFETY: 单核启动早期初始化全局静态堆，仅调用一次。
    unsafe { mm::init_heap() };

    // SAFETY: entry.S 保持 a1 为 OpenSBI 传入的设备树地址，当前恒等访问有效。
    let boot = unsafe { platform::probe_boot_info(dtb_start) };
    BOOT_TIMEBASE_HZ.store(boot.timebase_hz, Ordering::Relaxed);
    process::runtime::init(boot.random_seed, boot.realtime, boot.timebase_hz);
    net::init(boot.timebase_hz);
    hal::console_write_fmt(format_args!(
        "FocOS RAM: [{:#x}, {:#x}) ({} MiB), usable: [{:#x}, {:#x}), timebase: {} Hz\n",
        boot.ram.start,
        boot.ram.end,
        (boot.ram.end - boot.ram.start) / (1024 * 1024),
        boot.usable.start,
        boot.usable.end,
        boot.timebase_hz,
    ));

    mm::init_frame_allocator(
        mm::PhysAddr(boot.usable.start),
        mm::PhysAddr(boot.usable.end),
    );

    // SAFETY: 单核关中断，按实际链接段与 DTB RAM 上界建立内核 Sv39 页表并激活。
    let root_ppn =
        unsafe { mm::init_kernel_paging(boot.code, boot.rodata, boot.writable, boot.ram.end) };
    // SAFETY: 启动 hart 已有有效栈及内核恒等映射，此时 SIE 仍关闭。
    unsafe { hal::install_traps() };
    if boot
        .bootargs
        .split_whitespace()
        .take_while(|word| *word != "--")
        .any(|s| s == "focos.check-irq")
    {
        // SAFETY: 启动 hart 处于关中断状态，向量已安装，尚无任务使用定时器。
        unsafe { hal::check_irq_delivery(boot.timebase_hz) };
    }

    // 轻量底座冒烟：验证堆、O(1) 页帧回收与 Sv39 地址翻译。
    let frames_before = mm::available_frames();
    {
        let mut v = Vec::new();
        for i in 0..64usize {
            v.push(i);
        }
        assert_eq!(v.iter().sum::<usize>(), 63 * 64 / 2);

        let f1 = mm::alloc_frame().expect("alloc frame failed");
        let f2 = mm::alloc_frame().expect("alloc second frame failed");
        assert_ne!(f1.ppn, f2.ppn);
        let (pa, flags) = mm::translate_kernel_va(mm::VirtAddr(f1.ppn.start_addr().0))
            .expect("kernel identity translation missing");
        assert_eq!(pa, f1.ppn.start_addr());
        assert!(flags.contains(mm::PTEFlags::R | mm::PTEFlags::W));
    }
    assert_eq!(mm::available_frames(), frames_before);

    hal::console_write_fmt(format_args!(
        "FocOS Sv39 active: root={:#x}, free_frames={}\n",
        root_ppn.start_addr().0,
        frames_before,
    ));

    // SAFETY: 内核 Sv39 与高地址 MMIO 映射已激活，单核启动期探测全部 VirtIO 块设备。
    let mut disks =
        unsafe { VirtIOBlock::probe_all(&boot.virtio_mmio, boot.timebase_hz) }.into_iter();
    let words = boot_words(&boot.bootargs);
    let options = words.split(|word| word == "--").next().unwrap_or_default();
    let bcache_blocks = options
        .iter()
        .find_map(|word| word.strip_prefix("focos.bcache="))
        .map_or(DEFAULT_CACHE_BLOCKS, |value| {
            value
                .parse::<usize>()
                .ok()
                .filter(|&capacity| capacity <= MAX_CACHE_BLOCKS)
                .expect("focos.bcache must be 0..=16384")
        });
    let total_kib = ((boot.ram.end - boot.ram.start) / 1024) as u64;
    let explicit_disk_root = options.iter().any(|word| word == "root=/dev/vda");
    if options.iter().any(|word| word == "focos.check-mm") {
        process::check_user_memory();
    }
    let first_disk = disks.next();
    if let Some(blk) = &first_disk {
        let blocks = blk.block_count();
        hal::console_write_fmt(format_args!("FocOS virtio-blk: {blocks} blocks\n"));
    } else {
        hal::console_write("FocOS virtio-blk: none\n");
    }
    if explicit_disk_root {
        run_ext4_root(
            first_disk.expect("root=/dev/vda requested without a disk"),
            disks.next(),
            bcache_blocks,
            total_kib,
            &boot.bootargs,
            boot.timebase_hz,
        );
    } else {
        let mut first_disk = first_disk;
        let block_smoke = first_disk.as_mut().is_some_and(check_block_smoke);
        if !block_smoke {
            if options.iter().any(|word| word == "focos.ext4-smoke")
                && let Some(blk) = first_disk
            {
                run_ext4_smoke(blk, total_kib, &boot.bootargs);
            } else {
                boot_cpio_rootfs(
                    first_disk.into_iter().chain(disks),
                    &words,
                    bcache_blocks,
                    &boot.bootargs,
                    total_kib,
                    boot.timebase_hz,
                );
            }
        }
    }

    hal::console_write("FocOS: early S-mode boot\nFOCOS_BOOT_OK\n");
    hal::shutdown(false)
}

fn check_block_smoke(blk: &mut VirtIOBlock) -> bool {
    let blocks = blk.block_count();
    if blocks == 0 {
        return false;
    }
    let mut sec0 = [0u8; BLOCK_SIZE];
    blk.read_block(0, &mut sec0)
        .expect("virtio-blk read sector 0 failed");
    // 只有带魔数的专用盘才做写入、刷新和越界检查。
    if &sec0[..16] != b"FOCOS_BLK_TEST00" {
        return false;
    }
    let mut pattern = [0u8; BLOCK_SIZE];
    pattern[..16].copy_from_slice(b"FOCOS_BLK_WRIT01");
    for (i, byte) in pattern[16..].iter_mut().enumerate() {
        *byte = ((i * 7 + 3) & 0xff) as u8;
    }
    blk.write_block(1, &pattern)
        .expect("virtio-blk write sector 1 failed");
    blk.flush().expect("virtio-blk flush failed");
    let mut readback = [0u8; BLOCK_SIZE];
    blk.read_block(1, &mut readback)
        .expect("virtio-blk readback sector 1 failed");
    assert_eq!(readback, pattern, "virtio-blk readback mismatch");
    assert_eq!(
        blk.read_block(blocks, &mut readback),
        Err(BlockError::OutOfBounds)
    );
    assert_eq!(
        blk.read_block(0, &mut readback[..16]),
        Err(BlockError::InvalidBufferLength)
    );
    hal::console_write("FOCOS_BLK_OK\n");
    true
}

type DevBlocks = Vec<(String, Arc<dyn SharedBlockDevice>)>;

fn shared_virtio(blk: VirtIOBlock, bcache_blocks: usize) -> Arc<dyn SharedBlockDevice> {
    let ro = blk.read_only();
    Arc::new(CachedBlockDevice::new(blk, ro, bcache_blocks).expect("init block cache"))
}

fn disk_nodes(
    vda: Arc<dyn SharedBlockDevice>,
    extra: Option<VirtIOBlock>,
    bcache_blocks: usize,
) -> DevBlocks {
    let mut blocks = vec![("vda".to_string(), vda)];
    let vda2 = if let Some(blk) = extra {
        let vdb = shared_virtio(blk, bcache_blocks);
        blocks.push(("vdb".to_string(), vdb.clone()));
        probe_mbr_partition(&vdb, 1)
            .ok()
            .flatten()
            .or_else(|| probe_mbr_partition(&vdb, 0).ok().flatten())
            .unwrap_or(vdb)
    } else {
        let sparse = SparseBlockDevice::new(67_072, 8_192);
        let formatted = Fat32Fs::format(sparse).expect("format fallback /dev/vda2 failed");
        Arc::new(
            CachedBlockDevice::new(CountingBlockDevice::new(formatted), false, 0)
                .expect("init fallback vda2 cache"),
        )
    };
    blocks.push(("vda2".to_string(), vda2));
    blocks
}

fn mount_boot_filesystems(vfs: &Vfs, blocks: DevBlocks, bootargs: &str, total_kib: u64) {
    let sys_blocks = blocks.clone();
    vfs.mount(
        "/dev",
        Arc::new(
            DevFs::with_block_devices(Arc::new(KernelConsole::default()), blocks)
                .with_rng(process::runtime::fill_urandom),
        ),
    )
    .expect("mount /dev");
    vfs.mount(
        "/proc",
        Arc::new(ProcFs::new(Arc::new(KernelProcProvider {
            mount_ns: Arc::downgrade(vfs.namespace()),
            cmdline: format!("{}\n", bootargs.trim()),
            total_kib,
        }))),
    )
    .expect("mount /proc");
    vfs.mount("/sys", Arc::new(SysFs::new(sys_blocks)))
        .expect("mount /sys");
    let clock = vfs.clock();
    vfs.mount("/tmp", Arc::new(TmpFs::with_clock(5, clock)))
        .expect("mount /tmp");
    vfs.mount("/dev/shm", Arc::new(TmpFs::with_clock(6, clock)))
        .expect("mount /dev/shm");
}

fn run_ext4_root(
    blk: VirtIOBlock,
    extra_disk: Option<VirtIOBlock>,
    bcache_blocks: usize,
    total_kib: u64,
    bootargs: &str,
    frequency: u64,
) {
    let clock = FsClock::new(kernel_fs_timespec);
    let root_disk = shared_virtio(blk, bcache_blocks);
    let ro = root_disk.read_only();
    let fs = Arc::new(Ext4Filesystem::new(
        Ext4Fs::mount_with_clock(ArcBlockDevice(root_disk.clone()), clock, ro)
            .expect("Ext4 boot volume mount failed"),
    ));
    // 根卷在线期间允许读取裸盘，原始写入只能经过根文件系统。
    let vda: Arc<dyn SharedBlockDevice> = if ro {
        root_disk
    } else {
        Arc::new(ReadOnlySharedBlockDevice(root_disk))
    };
    let vfs = Vfs::with_clock_and_root_device(fs.clone(), clock, Some(&vda));
    mount_boot_filesystems(
        &vfs,
        disk_nodes(vda, extra_disk, bcache_blocks),
        bootargs,
        total_kib,
    );
    run_ext4_init(&vfs, bootargs, frequency);
    vfs.umount_all_non_root().expect("unmount submounts");
    vfs.sync_all().expect("sync root");
    fs.unmount().expect("unmount root");
}

fn boot_cpio_rootfs(
    mut disks: impl Iterator<Item = VirtIOBlock>,
    words: &[String],
    bcache_blocks: usize,
    bootargs: &str,
    total_kib: u64,
    frequency: u64,
) {
    let clock = FsClock::new(kernel_fs_timespec);
    let vfs = Vfs::with_clock_and_root_device(Arc::new(TmpFs::with_clock(1, clock)), clock, None);
    vfs.set_mode("/", "/", false, 0o755)
        .expect("set rootfs mode");
    unpack_newc_cpio(&vfs, ROOTFS_CPIO).expect("unpack rootfs.cpio");
    let blocks = disks.next().map_or_else(Vec::new, |blk| {
        disk_nodes(
            shared_virtio(blk, bcache_blocks),
            disks.next(),
            bcache_blocks,
        )
    });
    mount_boot_filesystems(&vfs, blocks, bootargs, total_kib);
    let mut parts = words.splitn(2, |word| word == "--");
    let options = parts.next().unwrap_or_default();
    let init = options
        .iter()
        .find_map(|word| word.strip_prefix("rdinit="))
        .unwrap_or("/sbin/init");
    let mut args = vec![init.to_string()];
    // /sbin/init reads the original boot command from /proc/cmdline.
    if init != "/sbin/init" {
        args.extend_from_slice(parts.next().unwrap_or_default());
    }
    let trace = options.iter().any(|word| word == "focos.trace");
    let status = launch_init(&vfs, init, args, "/", frequency, trace)
        .unwrap_or_else(|errno| panic!("cannot run {init}: errno {errno}"));
    vfs.umount_all_non_root().expect("unmount rootfs submounts");
    vfs.sync_all().expect("sync rootfs");
    assert_eq!(status, 0, "init failed");
}

/// DTB 启动参数以空白分词；双引号保留单个参数内的空白，例如传给 sh -c 的命令。
fn boot_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut started = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && quoted && matches!(chars.peek(), Some('"' | '\\')) {
            word.push(chars.next().expect("peeked escape"));
            started = true;
        } else if ch == '"' {
            quoted = !quoted;
            started = true;
        } else if ch.is_whitespace() && !quoted {
            if started {
                words.push(core::mem::take(&mut word));
                started = false;
            }
        } else {
            word.push(ch);
            started = true;
        }
    }
    assert!(!quoted, "unclosed quote in bootargs");
    if started {
        words.push(word);
    }
    words
}

fn launch_init(
    vfs: &Vfs,
    path: &str,
    argv: Vec<String>,
    cwd: &str,
    frequency: u64,
    trace: bool,
) -> Result<i32, isize> {
    hal::console_write_fmt(format_args!("FocOS exec {path} cwd={cwd}\n"));
    // SAFETY: 进入单 hart 调度前已安装异常向量、建立内核映射并关闭本核中断。
    let status = unsafe { process::run(vfs.clone(), path, argv, cwd, frequency, trace) }?;
    if status & 127 != 0 {
        hal::console_write_fmt(format_args!("FocOS init signal={}\n", status & 127));
    } else {
        hal::console_write_fmt(format_args!("FocOS init exit={}\n", status >> 8));
    }
    Ok(status)
}

fn reset_init_environment(vfs: &Vfs) -> Result<(), FsError> {
    vfs.umount_mounts_except(&["/", "/dev", "/proc", "/sys", "/tmp", "/dev/shm"])?;
    vfs.umount("/dev/shm")?;
    vfs.umount("/tmp")?;
    let clock = vfs.clock();
    vfs.mount("/tmp", Arc::new(TmpFs::with_clock(5, clock)))?;
    vfs.mount("/dev/shm", Arc::new(TmpFs::with_clock(6, clock)))
}

fn run_ext4_init(vfs: &Vfs, bootargs: &str, frequency: u64) {
    let words = boot_words(bootargs);
    let mut parts = words.splitn(2, |word| word == "--");
    let options = parts.next().unwrap_or_default();
    let option = |name: &str| options.iter().find_map(|word| word.strip_prefix(name));
    let init = option("init=");
    let repeats = option("focos.repeat-init=").map_or(1, |value| {
        assert!(init.is_some(), "focos.repeat-init requires init=");
        value
            .parse::<usize>()
            .ok()
            .filter(|&n| n >= 1)
            .expect("focos.repeat-init must be a positive integer")
    });
    let path = init.unwrap_or_else(|| {
        ["/sbin/init", "/init"]
            .into_iter()
            .find(|path| match vfs.stat("/", path, true) {
                Ok(_) => true,
                Err(FsError::NotFound) => false,
                Err(err) => panic!("cannot inspect {path}: {err:?}"),
            })
            .expect("Ext4 root volume has no /sbin/init or /init")
    });
    let mut argv = vec![path.to_string()];
    argv.extend_from_slice(parts.next().unwrap_or_default());
    let cwd = option("cwd=").unwrap_or("/");
    let trace = options.iter().any(|word| word == "focos.trace");
    for round in 1..=repeats {
        let result = launch_init(vfs, path, argv.clone(), cwd, frequency, trace);
        if round < repeats {
            reset_init_environment(vfs)
                .unwrap_or_else(|err| panic!("init cleanup failed after round {round}: {err:?}"));
        }
        let status = result.unwrap_or_else(|errno| panic!("cannot run {path}: errno {errno}"));
        assert_eq!(status, 0, "init failed");
    }
}

/// 输出失败标记和具体原因，再请求失败关机。
#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    hal::console_write("FOCOS_PANIC\n");
    hal::console_write_fmt(format_args!("{info}\n"));
    hal::shutdown(true)
}

/// 临时 VirtIO-Ext4 落盘冒烟（仅在 `focos.ext4-smoke` 且盘带 `/.focos_ext4_test` 标记时运行；
/// 待系统调用接入统一 VFS 后由官方测试替代）。
fn run_ext4_smoke(mut blk: VirtIOBlock, total_kib: u64, bootargs: &str) {
    if blk.block_count() <= 2 {
        return;
    }
    let mut superblock = [0; BLOCK_SIZE];
    blk.read_block(2, &mut superblock)
        .expect("ext4 smoke disk read failed");
    if superblock[56..58] != [0x53, 0xef] {
        return;
    }
    let is_test_disk = {
        let mut ro = Ext4Fs::mount_readonly(&mut blk).expect("ext4 ro probe failed");
        let has_marker = match ro.resolve_path("/.focos_ext4_test", true) {
            Ok(_) => true,
            Err(FsError::NotFound) => false,
            Err(err) => panic!("ext4 ro marker probe failed: {err:?}"),
        };
        ro.unmount().expect("ext4 ro unmount failed");
        has_marker
    };
    if !is_test_disk {
        return;
    }
    let root_fs = Arc::new(Ext4Filesystem::new(
        Ext4Fs::mount_with_clock(blk, FsClock::new(kernel_fs_timespec), false)
            .expect("ext4 mount failed"),
    ));
    let vfs = Vfs::new(root_fs.clone());
    vfs.mount("/dev", Arc::new(DevFs::new(Arc::new(NullConsole))))
        .expect("mount /dev failed");
    vfs.mount(
        "/proc",
        Arc::new(ProcFs::new(Arc::new(KernelProcProvider {
            mount_ns: Arc::downgrade(vfs.namespace()),
            cmdline: format!("{}\n", bootargs.trim()),
            total_kib,
        }))),
    )
    .expect("mount /proc failed");

    let seed_f = vfs
        .open("/", "/seed.txt", OpenFlags::RDONLY, 0)
        .expect("open /seed.txt failed");
    let mut seed = [0u8; 32];
    let sn = seed_f.read(&mut seed).expect("read /seed.txt failed");
    assert_eq!(&seed[..sn], b"FOCOS_EXT4_SEED_V1\n");
    drop(seed_f);

    vfs.mkdir("/", "/out", 0o755).expect("mkdir /out failed");
    let payload: Vec<u8> = (0..8192usize)
        .map(|i| ((i * 11 + 5) & 0xff) as u8)
        .collect();
    let f = vfs
        .open(
            "/out",
            "hello.txt",
            OpenFlags::RDWR | OpenFlags::CREAT | OpenFlags::TRUNC,
            0o644,
        )
        .expect("create /out/hello.txt failed");
    assert_eq!(f.write(&payload).expect("write failed"), payload.len());
    drop(f);
    vfs.rename("/out", "hello.txt", "renamed.txt")
        .expect("rename failed");
    assert_eq!(
        vfs.stat("/", "/out/hello.txt", false),
        Err(FsError::NotFound)
    );
    if process::runtime::realtime_ns().is_some() {
        assert!(
            vfs.stat("/", "/out/renamed.txt", true)
                .expect("stat renamed failed")
                .mtime
                > 0
        );
    }

    let mf = vfs
        .open("/", "/proc/mounts", OpenFlags::RDONLY, 0)
        .expect("open /proc/mounts failed");
    let mut mbuf = [0u8; 128];
    let mn = mf.read(&mut mbuf).unwrap();
    let mstr = core::str::from_utf8(&mbuf[..mn]).unwrap();
    assert!(mstr.contains("ext4 / ext4 rw") && mstr.contains("proc /proc proc ro"));
    drop(mf);

    vfs.sync_all().expect("vfs sync failed");
    root_fs.unmount().expect("ext4 unmount failed");
    hal::console_write("FOCOS_EXT4_OK\n");
}
