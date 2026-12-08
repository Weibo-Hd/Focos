use core::arch::asm;
use core::ffi::CStr;
use core::ptr;

pub type Result<T> = core::result::Result<T, i32>;

pub const ENOENT: i32 = 2;
pub const ESRCH: i32 = 3;
pub const EINTR: i32 = 4;
pub const EIO: i32 = 5;
pub const E2BIG: i32 = 7;
pub const EBADF: i32 = 9;
pub const ECHILD: i32 = 10;
pub const EACCES: i32 = 13;
pub const EINVAL: i32 = 22;
pub const EROFS: i32 = 30;

pub const AT_FDCWD: usize = (-100isize) as usize;
pub const AT_SYMLINK_NOFOLLOW: usize = 0x100;
pub const O_RDONLY: usize = 0;
pub const O_RDWR: usize = 2;
pub const O_WRONLY: usize = 1;
pub const O_CREAT: usize = 0o100;
pub const O_EXCL: usize = 0o200;
pub const O_TRUNC: usize = 0o1000;
pub const O_DIRECTORY: usize = 0o200000;
pub const O_CLOEXEC: usize = 0o2000000;
pub const S_IFMT: u32 = 0o170000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFDIR: u32 = 0o040000;
pub const MS_RDONLY: usize = 1;
pub const MS_REMOUNT: usize = 32;
pub const MS_BIND: usize = 4096;
pub const MS_REC: usize = 16384;
pub const MS_PRIVATE: usize = 1 << 18;
pub const CLONE_NEWNS: usize = 0x0002_0000;
pub const CLOCK_MONOTONIC: usize = 1;
pub const SIGCHLD: usize = 17;
pub const SIGKILL: usize = 9;

#[repr(C)]
#[derive(Default)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pad1: u64,
    pub size: i64,
    pub blksize: i32,
    pad2: i32,
    pub blocks: i64,
    pub atime: Timespec,
    pub mtime: Timespec,
    pub ctime: Timespec,
    unused: [u32; 2],
}

#[repr(C)]
#[derive(Default)]
pub struct Timespec {
    pub sec: i64,
    pub nsec: i64,
}

// The variable-length name starts at offset 19, before the struct's tail padding.
#[repr(C)]
pub struct LinuxDirent64 {
    pub ino: u64,
    pub offset: i64,
    pub reclen: u16,
    pub kind: u8,
    pub name: [u8; 0],
}

fn call(number: usize, args: [usize; 5]) -> Result<usize> {
    let value: isize;
    // SAFETY: The wrappers provide Linux syscall arguments, with buffers live across ecall.
    unsafe {
        asm!("ecall", inlateout("a0") args[0] => value, in("a1") args[1],
            in("a2") args[2], in("a3") args[3], in("a4") args[4],
            in("a5") 0usize, in("a7") number, options(nostack));
    }
    if value < 0 {
        Err((-value) as i32)
    } else {
        Ok(value as usize)
    }
}

pub fn getcwd(buf: &mut [u8]) -> Result<usize> {
    call(17, [buf.as_mut_ptr() as usize, buf.len(), 0, 0, 0])
}

pub fn dup3(oldfd: usize, newfd: usize, flags: usize) -> Result<usize> {
    call(24, [oldfd, newfd, flags, 0, 0])
}

pub fn mkdir(path: &CStr, mode: usize) -> Result<usize> {
    call(34, [AT_FDCWD, path.as_ptr() as usize, mode, 0, 0])
}

pub fn unlink(path: &CStr, flags: usize) -> Result<usize> {
    call(35, [AT_FDCWD, path.as_ptr() as usize, flags, 0, 0])
}

pub fn symlink(target: &CStr, path: &CStr) -> Result<usize> {
    call(
        36,
        [
            target.as_ptr() as usize,
            AT_FDCWD,
            path.as_ptr() as usize,
            0,
            0,
        ],
    )
}

pub fn umount(target: &CStr) -> Result<usize> {
    call(39, [target.as_ptr() as usize, 0, 0, 0, 0])
}

pub fn mount(
    source: Option<&CStr>,
    target: &CStr,
    kind: Option<&CStr>,
    flags: usize,
) -> Result<usize> {
    let ptr = |s: Option<&CStr>| s.map_or(0, |s| s.as_ptr() as usize);
    call(
        40,
        [ptr(source), target.as_ptr() as usize, ptr(kind), flags, 0],
    )
}

pub fn chdir(path: &CStr) -> Result<usize> {
    call(49, [path.as_ptr() as usize, 0, 0, 0, 0])
}

pub fn open(path: &CStr, flags: usize, mode: usize) -> Result<usize> {
    call(56, [AT_FDCWD, path.as_ptr() as usize, flags, mode, 0])
}

pub fn close(fd: usize) -> Result<usize> {
    call(57, [fd, 0, 0, 0, 0])
}

pub fn pipe2(fds: &mut [i32; 2], flags: usize) -> Result<usize> {
    call(59, [fds.as_mut_ptr() as usize, flags, 0, 0, 0])
}

pub fn getdents64(fd: usize, buf: &mut [u8]) -> Result<usize> {
    call(61, [fd, buf.as_mut_ptr() as usize, buf.len(), 0, 0])
}

pub fn read(fd: usize, buf: &mut [u8]) -> Result<usize> {
    call(63, [fd, buf.as_mut_ptr() as usize, buf.len(), 0, 0])
}

pub fn write(fd: usize, buf: &[u8]) -> Result<usize> {
    call(64, [fd, buf.as_ptr() as usize, buf.len(), 0, 0])
}

pub fn pread64(fd: usize, buf: &mut [u8], offset: u64) -> Result<usize> {
    call(
        67,
        [fd, buf.as_mut_ptr() as usize, buf.len(), offset as usize, 0],
    )
}

pub fn fstatat(fd: usize, path: &CStr, stat: &mut Stat, flags: usize) -> Result<usize> {
    call(
        79,
        [
            fd,
            path.as_ptr() as usize,
            stat as *mut Stat as usize,
            flags,
            0,
        ],
    )
}

pub fn fstat(fd: usize, stat: &mut Stat) -> Result<usize> {
    call(80, [fd, stat as *mut Stat as usize, 0, 0, 0])
}

pub fn sync() -> Result<usize> {
    call(81, [0; 5])
}

pub fn exit(code: i32) -> ! {
    let _ = call(93, [code as usize, 0, 0, 0, 0]);
    unreachable!()
}

pub fn exit_group(code: i32) -> ! {
    let _ = call(94, [code as usize, 0, 0, 0, 0]);
    exit(code)
}

pub fn unshare(flags: usize) -> Result<usize> {
    call(97, [flags, 0, 0, 0, 0])
}

pub fn nanosleep(request: &Timespec, remaining: Option<&mut Timespec>) -> Result<usize> {
    let remaining = remaining.map_or(ptr::null_mut(), |ts| ts as *mut Timespec);
    call(
        101,
        [
            request as *const Timespec as usize,
            remaining as usize,
            0,
            0,
            0,
        ],
    )
}

pub fn clock_gettime(clock_id: usize, ts: &mut Timespec) -> Result<usize> {
    call(113, [clock_id, ts as *mut Timespec as usize, 0, 0, 0])
}

pub fn monotonic_ns() -> Result<u64> {
    let mut ts = Timespec::default();
    clock_gettime(CLOCK_MONOTONIC, &mut ts)?;
    let sec = u64::try_from(ts.sec).map_err(|_| EINVAL)?;
    let nsec = u64::try_from(ts.nsec).map_err(|_| EINVAL)?;
    if nsec >= 1_000_000_000 {
        return Err(EINVAL);
    }
    sec.checked_mul(1_000_000_000)
        .and_then(|ns| ns.checked_add(nsec))
        .ok_or(EINVAL)
}

pub fn sched_yield() -> Result<usize> {
    call(124, [0; 5])
}

pub fn kill(pid: i32, signal: usize) -> Result<usize> {
    call(129, [pid as usize, signal, 0, 0, 0])
}

pub fn getpid() -> Result<usize> {
    call(172, [0; 5])
}

pub fn fork() -> Result<usize> {
    // Linux clone(SIGCHLD, NULL, NULL, NULL, NULL) uses the current stack with fork semantics.
    call(220, [SIGCHLD, 0, 0, 0, 0])
}

pub fn execve(
    path: &CStr,
    argv: &[*const core::ffi::c_char],
    env: &[*const core::ffi::c_char],
) -> Result<usize> {
    call(
        221,
        [
            path.as_ptr() as usize,
            argv.as_ptr() as usize,
            env.as_ptr() as usize,
            0,
            0,
        ],
    )
}

pub fn wait4(pid: i32, status: &mut i32) -> Result<usize> {
    call(260, [pid as usize, status as *mut i32 as usize, 0, 0, 0])
}
