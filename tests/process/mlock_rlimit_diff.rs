//! 同一个静态 ELF 核对 FocOS 与 RISC-V Linux 的锁页和资源限制。
#![no_std]
#![no_main]

use core::arch::asm;
use core::ffi::{CStr, c_char};
use core::fmt::{self, Write};
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

const AT_FDCWD: usize = -100isize as usize;
const O_RDONLY: usize = 0;
const O_WRONLY: usize = 1;
const O_RDWR: usize = 2;
const O_CREAT: usize = 0o100;
const O_TRUNC: usize = 0o1000;
const O_CLOEXEC: usize = 0o2000000;
const NR_FINIT_MODULE: usize = 273;
const NR_GETPID: usize = 172;
const NR_FCHMODAT: usize = 53;
const NR_CLONE: usize = 220;
const NR_CLOSE: usize = 57;
const NR_EXECVE: usize = 221;
const NR_EXIT: usize = 93;
const NR_EXIT_GROUP: usize = 94;
const NR_FCHOWNAT: usize = 54;
const NR_MKDIRAT: usize = 34;
const NR_MOUNT: usize = 40;
const NR_OPENAT: usize = 56;
const NR_READ: usize = 63;
const NR_WRITE: usize = 64;

core::arch::global_asm!(
    ".section .text.entry, \"ax\"",
    ".globl _start",
    "_start:",
    // Static PIE bootstrap. The linker places _start at 0x200 and keeps
    // relocation targets in the writable load segment.
    "lla t0, _start",
    "li t1, 0x200",
    "sub t0, t0, t1",
    "lla t1, _DYNAMIC",
    "li t2, 0",
    "li t3, 0",
    "1:",
    "ld t4, 0(t1)",
    "beqz t4, 4f",
    "ld t5, 8(t1)",
    "addi t1, t1, 16",
    "li t6, 7",
    "bne t4, t6, 2f",
    "add t2, t5, t0",
    "j 1b",
    "2:",
    "li t6, 8",
    "bne t4, t6, 1b",
    "mv t3, t5",
    "j 1b",
    "4:",
    "add t3, t2, t3",
    "5:",
    "beq t2, t3, 6f",
    "ld t4, 0(t2)",
    "ld t5, 16(t2)",
    "add t4, t4, t0",
    "add t5, t5, t0",
    "sd t5, 0(t4)",
    "addi t2, t2, 24",
    "j 5b",
    "6:",
    "mv a0, sp",
    "tail main_entry",
);

fn sc(n: usize, a0: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize) -> isize {
    let out: isize;
    // SAFETY: Caller supplies valid Linux RISC-V syscall arguments.
    unsafe {
        asm!(
            "ecall",
            in("a7") n,
            inlateout("a0") a0 => out,
            in("a1") a1,
            in("a2") a2,
            in("a3") a3,
            in("a4") a4,
            in("a5") a5,
            options(nostack),
        );
    }
    out
}

struct Serial;

impl Write for Serial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut bytes = s.as_bytes();
        while !bytes.is_empty() {
            let n = sc(NR_WRITE, 1, bytes.as_ptr() as usize, bytes.len(), 0, 0, 0);
            if n <= 0 {
                return Err(fmt::Error);
            }
            bytes = &bytes[n as usize..];
        }
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let _ = writeln!(Serial, "MLOCK_RLIMIT_DIFF_FAILED\n{info}");
    exit(255);
}

fn exit(code: i32) -> ! {
    let _ = sc(NR_EXIT_GROUP, code as usize, 0, 0, 0, 0, 0);
    let _ = sc(NR_EXIT, code as usize, 0, 0, 0, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

fn case(name: &str, value: isize) {
    writeln!(Serial, "CASE {name} = {value}").unwrap();
}

fn openat(path: &CStr, flags: usize, mode: usize) -> isize {
    sc(
        NR_OPENAT,
        AT_FDCWD,
        path.as_ptr() as usize,
        flags,
        mode,
        0,
        0,
    )
}

fn close(fd: usize) -> isize {
    sc(NR_CLOSE, fd, 0, 0, 0, 0, 0)
}

fn mkdir(path: &CStr, mode: usize) -> isize {
    sc(NR_MKDIRAT, AT_FDCWD, path.as_ptr() as usize, mode, 0, 0, 0)
}

fn mount(src: Option<&CStr>, dst: &CStr, fstype: Option<&CStr>, flags: usize) -> isize {
    let s = src.map_or(0, |p| p.as_ptr() as usize);
    let f = fstype.map_or(0, |p| p.as_ptr() as usize);
    sc(NR_MOUNT, s, dst.as_ptr() as usize, f, flags, 0, 0)
}

fn write_file(path: &CStr, data: &[u8], mode: usize) {
    let fd = openat(path, O_CREAT | O_WRONLY | O_TRUNC | O_CLOEXEC, mode);
    assert!(fd >= 0, "open for write failed: {path:?} -> {fd}");
    let fd = fd as usize;
    let mut rest = data;
    while !rest.is_empty() {
        let n = sc(NR_WRITE, fd, rest.as_ptr() as usize, rest.len(), 0, 0, 0);
        assert!(n > 0, "write failed: {n}");
        rest = &rest[n as usize..];
    }
    assert_eq!(close(fd), 0);
}

fn read_file<'a>(path: &CStr, buf: &'a mut [u8]) -> Result<&'a [u8], isize> {
    let fd = openat(path, O_RDONLY | O_CLOEXEC, 0);
    if fd < 0 {
        return Err(fd);
    }
    let fd = fd as usize;
    let mut total = 0;
    while total < buf.len() {
        let n = sc(
            NR_READ,
            fd,
            buf[total..].as_mut_ptr() as usize,
            buf.len() - total,
            0,
            0,
            0,
        );
        if n < 0 {
            let _ = close(fd);
            return Err(n);
        }
        if n == 0 {
            break;
        }
        total += n as usize;
    }
    assert_eq!(close(fd), 0);
    Ok(&buf[..total])
}

fn clone_child(flags: usize) -> isize {
    sc(NR_CLONE, flags, 0, 0, 0, 0, 0)
}

fn ok(rc: isize) -> usize {
    assert!(rc >= 0, "unexpected syscall error: {rc}");
    rc as usize
}

fn open_result(path: &CStr, flags: usize, mode: usize) -> isize {
    let fd = openat(path, flags, mode);
    if fd < 0 { fd } else { close(fd as usize) }
}

fn chmod(path: &CStr, mode: usize) -> isize {
    sc(NR_FCHMODAT, AT_FDCWD, path.as_ptr() as usize, mode, 0, 0, 0)
}

fn chown(path: &CStr, uid: usize, gid: usize) -> isize {
    sc(
        NR_FCHOWNAT,
        AT_FDCWD,
        path.as_ptr() as usize,
        uid,
        gid,
        0,
        0,
    )
}

struct PathBuffer {
    bytes: [u8; 96],
    len: usize,
}

impl PathBuffer {
    fn new() -> Self {
        Self {
            bytes: [0; 96],
            len: 0,
        }
    }

    fn as_cstr(&self) -> &CStr {
        CStr::from_bytes_with_nul(&self.bytes[..=self.len]).unwrap()
    }
}

impl Write for PathBuffer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len + s.len();
        if end >= self.bytes.len() {
            return Err(fmt::Error);
        }
        self.bytes[self.len..end].copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn mount_ext4() {
    if open_result(c"/modules/ext4.ko", O_RDONLY, 0) == 0 {
        for path in [
            c"/modules/virtio_ring.ko",
            c"/modules/virtio.ko",
            c"/modules/virtio_mmio.ko",
            c"/modules/virtio_blk.ko",
            c"/modules/crc16.ko",
            c"/modules/mbcache.ko",
            c"/modules/jbd2.ko",
            c"/modules/ext4.ko",
        ] {
            let fd = ok(openat(path, O_RDONLY, 0));
            let rc = sc(NR_FINIT_MODULE, fd, c"".as_ptr() as usize, 0, 0, 0, 0);
            assert!(matches!(rc, 0 | -17), "load {path:?}: {rc}");
            assert_eq!(close(fd), 0);
        }
    }
    let dev = match open_result(c"/dev/vdb", O_RDONLY, 0) {
        0 => c"/dev/vdb",
        -2 => c"/dev/vda",
        rc => panic!("probe /dev/vdb: {rc}"),
    };
    assert_eq!(mount(Some(dev), c"/ext4_work", Some(c"ext4"), 0), 0);
}

fn exec(path: &CStr, arg: &CStr) -> isize {
    let argv = [path.as_ptr(), arg.as_ptr(), ptr::null()];
    let envp = [ptr::null::<c_char>()];
    sc(
        NR_EXECVE,
        path.as_ptr() as usize,
        argv.as_ptr() as usize,
        envp.as_ptr() as usize,
        0,
        0,
        0,
    )
}

fn auxv(sp: *const usize, key: usize) -> usize {
    // SAFETY: Linux entry stack has argc, argv[argc], NULL, envp[..], NULL, auxv pairs.
    unsafe {
        let argc = *sp;
        let mut p = sp.add(1 + argc + 1);
        while *p != 0 {
            p = p.add(1);
        }
        p = p.add(1);
        while *p != 0 {
            if *p == key {
                return *p.add(1);
            }
            p = p.add(2);
        }
    }
    panic!("missing auxv key {key}");
}

fn write_pt_interp_elf(path: &CStr, interp: &[u8], uid: usize, gid: usize, mode: usize) {
    let mut init_hdr = [0u8; 64];
    assert_eq!(read_file(c"/init", &mut init_hdr).unwrap().len(), 64);
    let mut elf = [0u8; 256];
    elf[0..16].copy_from_slice(&init_hdr[0..16]);
    elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf[18..20].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    elf[20..24].copy_from_slice(&1u32.to_le_bytes());
    elf[24..32].copy_from_slice(&0x4000_00c0u64.to_le_bytes());
    elf[32..40].copy_from_slice(&64u64.to_le_bytes());
    elf[48..52].copy_from_slice(&init_hdr[48..52]); // preserve RISC-V ABI e_flags
    elf[52..54].copy_from_slice(&64u16.to_le_bytes());
    elf[54..56].copy_from_slice(&56u16.to_le_bytes());
    elf[56..58].copy_from_slice(&2u16.to_le_bytes());

    elf[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf[68..72].copy_from_slice(&5u32.to_le_bytes()); // PF_R | PF_X
    elf[80..88].copy_from_slice(&0x4000_0000u64.to_le_bytes());
    elf[88..96].copy_from_slice(&0x4000_0000u64.to_le_bytes());
    elf[96..104].copy_from_slice(&256u64.to_le_bytes());
    elf[104..112].copy_from_slice(&256u64.to_le_bytes());
    elf[112..120].copy_from_slice(&0x1000u64.to_le_bytes());

    let n = interp.len() as u64;
    elf[120..124].copy_from_slice(&3u32.to_le_bytes()); // PT_INTERP
    elf[124..128].copy_from_slice(&4u32.to_le_bytes()); // PF_R
    elf[128..136].copy_from_slice(&208u64.to_le_bytes());
    elf[136..144].copy_from_slice(&0x4000_00d0u64.to_le_bytes());
    elf[144..152].copy_from_slice(&0x4000_00d0u64.to_le_bytes());
    elf[152..160].copy_from_slice(&n.to_le_bytes());
    elf[160..168].copy_from_slice(&n.to_le_bytes());
    elf[168..176].copy_from_slice(&1u64.to_le_bytes());

    elf[192..196].copy_from_slice(&0x0000_0513u32.to_le_bytes()); // li a0, 0
    elf[196..200].copy_from_slice(&0x05e0_0893u32.to_le_bytes()); // li a7, 94
    elf[200..204].copy_from_slice(&0x0000_0073u32.to_le_bytes()); // ecall
    elf[208..208 + interp.len()].copy_from_slice(interp);

    write_file(path, &elf, 0o600);
    assert_eq!(chown(path, uid, gid), 0);
    assert_eq!(chmod(path, mode), 0);
}

const PAGE: usize = 4096;
const MIB: usize = 1024 * 1024;
const HOLE: usize = 0x2000_0000;
const PROT_NONE: usize = 0;
const PROT_READ: usize = 1;
const RW: usize = 3;
const PRIVATE: usize = 2;
const SHARED: usize = 1;
const MAP_FIXED: usize = 0x10;
const MCL_CURRENT: usize = 1;
const MCL_FUTURE: usize = 2;
const MCL_ONFAULT: usize = 4;
const MLOCK_ONFAULT: usize = 1;
const SIGCHLD: usize = 17;
const SIGXCPU: usize = 24;
const SIGXFSZ: usize = 25;
const CLONE_NEWNS: usize = 0x0002_0000;
const RLIMIT_CPU: usize = 0;
const RLIMIT_FSIZE: usize = 1;
const RLIMIT_DATA: usize = 2;
const RLIMIT_NPROC: usize = 6;
const RLIMIT_MEMLOCK: usize = 8;
const RLIMIT_AS: usize = 9;
const RLIMIT_RTPRIO: usize = 14;

fn call(nr: usize, a: usize, b: usize, c: usize) -> isize {
    sc(nr, a, b, c, 0, 0, 0)
}

fn wait(pid: isize) -> i32 {
    assert!(pid > 0, "invalid child PID {pid}");
    let mut status = 0;
    assert_eq!(call(260, pid as usize, (&raw mut status) as usize, 0), pid);
    status
}

fn fork_ok(check: impl FnOnce()) {
    let pid = clone_child(SIGCHLD);
    if pid == 0 {
        check();
        exit(0);
    }
    assert_eq!(wait(pid), 0);
}

// 每项在独立进程中运行。父进程仅在收到正常退出结果后输出契约记录。
fn isolated(name: &str, flags: usize, check: impl FnOnce() -> isize) -> bool {
    let pid = clone_child(SIGCHLD | flags);
    if pid == 0 {
        let result = check();
        assert!((-63..=63).contains(&result));
        exit((result + 64) as i32);
    }
    let status = wait(pid);
    if status & 0x7f == 0 && (1..=127).contains(&(status >> 8)) {
        case(name, ((status >> 8) - 64) as isize);
        true
    } else {
        writeln!(Serial, "case {name} failed: wait status {status:#x}").unwrap();
        false
    }
}

fn field_kib(path: &CStr, field: &[u8]) -> usize {
    let mut buf = [0u8; 4096];
    let text = read_file(path, &mut buf).unwrap();
    let value = text
        .split(|&ch| ch == b'\n')
        .find_map(|line| line.strip_prefix(field))
        .unwrap_or_else(|| panic!("missing status field in {path:?}"));
    let mut words = value
        .split(|ch| ch.is_ascii_whitespace())
        .filter(|w| !w.is_empty());
    let digits = words.next().unwrap();
    assert_eq!(words.next(), Some(b"kB".as_slice()));
    assert!(words.next().is_none());
    core::str::from_utf8(digits).unwrap().parse().unwrap()
}

fn vmlck() -> usize {
    field_kib(c"/proc/self/status", b"VmLck:")
}

fn mmap(addr: usize, len: usize, prot: usize, flags: usize) -> isize {
    sc(222, addr, len, prot, flags | 0x20, usize::MAX, 0)
}

fn anon(pages: usize, prot: usize) -> usize {
    ok(mmap(0, pages * PAGE, prot, PRIVATE))
}

fn mlock(addr: usize, len: usize) -> isize {
    call(228, addr, len, 0)
}

fn munlock(addr: usize, len: usize) -> isize {
    call(229, addr, len, 0)
}

fn mlock2(addr: usize, len: usize, flags: usize) -> isize {
    call(284, addr, len, flags)
}

fn mlockall(flags: usize) -> isize {
    call(230, flags, 0, 0)
}

fn munlockall() -> isize {
    call(231, 0, 0, 0)
}

fn remap(addr: usize, old: usize, new: usize) -> isize {
    sc(216, addr, old, new, 1, 0, 0) // MREMAP_MAYMOVE
}

fn brk(addr: usize) -> usize {
    ok(call(214, addr, 0, 0))
}

fn touch(addr: usize, before: u8, after: u8) {
    // SAFETY: The caller supplies a readable, writable mapped byte.
    unsafe {
        let p = addr as *mut u8;
        assert_eq!(p.read_volatile(), before);
        p.write_volatile(after);
        assert_eq!(p.read_volatile(), after);
    }
}

fn vma_cases(run: &mut impl FnMut(&str, usize, fn() -> isize)) {
    run("vmlck_initial_zero", 0, || {
        let mut path = PathBuffer::new();
        write!(path, "/proc/{}/status", call(NR_GETPID, 0, 0, 0)).unwrap();
        assert_eq!(field_kib(path.as_cstr(), b"VmLck:"), 0);
        vmlck() as isize
    });
    run("mlock_unmapped_len0_ok", 0, || mlock(HOLE, 0));
    run("munlock_unmapped_len0_ok", 0, || munlock(HOLE, 0));
    run("mlock_unmapped_enomem", 0, || mlock(HOLE, PAGE));
    run("munlock_unmapped_enomem", 0, || munlock(HOLE, PAGE));
    run("mlock2_invalid_flag_einval", 0, || {
        mlock2(anon(1, RW), PAGE, 2)
    });
    run("mlockall_zero_flag_einval", 0, || mlockall(0));
    run("mlockall_bad_flag_einval", 0, || mlockall(8));
    run("mlockall_onfault_only_einval", 0, || mlockall(MCL_ONFAULT));
    run("mlock_lazy_anon_materializes_and_vmlck", 0, || {
        let p = anon(4, RW);
        assert_eq!(mlock(p, 4 * PAGE), 0);
        assert_eq!(vmlck(), 16);
        for i in 0..4 {
            touch(p + i * PAGE, 0, 17);
        }
        assert_eq!(munlock(p, 4 * PAGE), 0);
        vmlck() as isize
    });
    run("mlock_unaligned_addr_rounds_outward_2pages", 0, || {
        let p = anon(3, RW);
        assert_eq!(mlock(p + PAGE / 2, PAGE), 0);
        vmlck() as isize
    });
    run(
        "mlock_overlap_no_double_charge_and_partial_munlock",
        0,
        || {
            let p = anon(4, RW);
            assert_eq!(mlock(p, 3 * PAGE), 0);
            assert_eq!(vmlck(), 12);
            assert_eq!(mlock(p + PAGE, 3 * PAGE), 0);
            assert_eq!(vmlck(), 16);
            assert_eq!(munlock(p + PAGE, PAGE), 0);
            assert_eq!(vmlck(), 12);
            assert_eq!(call(215, p, 4 * PAGE, 0), 0);
            vmlck() as isize
        },
    );
    run(
        "mlock_breaks_cow_after_fork_and_child_not_inherited",
        0,
        || {
            let p = anon(2, RW);
            touch(p, 0, 17);
            touch(p + PAGE, 0, 19);
            assert_eq!(mlock(p, 2 * PAGE), 0);
            assert_eq!(vmlck(), 8);
            fork_ok(|| {
                assert_eq!(vmlck(), 0);
                assert_eq!(mlock(p, 2 * PAGE), 0);
                assert_eq!(vmlck(), 8);
                touch(p, 17, 23);
                touch(p + PAGE, 19, 29);
            });
            touch(p, 17, 17);
            touch(p + PAGE, 19, 19);
            vmlck() as isize
        },
    );
    run("mlock2_onfault_charges_vmlck_and_faults_cleanly", 0, || {
        let p = anon(2, RW);
        assert_eq!(mlock2(p, 2 * PAGE, MLOCK_ONFAULT), 0);
        assert_eq!(vmlck(), 8);
        touch(p, 0, 1);
        touch(p + PAGE, 0, 2);
        vmlck() as isize
    });
    run(
        "mlock_prot_none_enomem_still_locks_vma_and_onfault_ok",
        0,
        || {
            let p = anon(1, PROT_NONE);
            assert_eq!(mlock(p, PAGE), -12);
            assert_eq!(vmlck(), 4);
            assert_eq!(munlock(p, PAGE), 0);
            assert_eq!(vmlck(), 0);
            assert_eq!(mlock2(p, PAGE, MLOCK_ONFAULT), 0);
            vmlck() as isize
        },
    );
    run("mprotect_preserves_locked_state", 0, || {
        let p = anon(1, RW);
        assert_eq!(mlock(p, PAGE), 0);
        assert_eq!(vmlck(), 4);
        assert_eq!(call(226, p, PAGE, PROT_READ), 0);
        vmlck() as isize
    });
    run("madvise_dontneed_on_locked_einval", 0, || {
        const MADV_DONTNEED: usize = 4;
        let p = anon(1, RW);
        assert_eq!(mlock(p, PAGE), 0);
        touch(p, 0, 42);
        let locked = call(233, p, PAGE, MADV_DONTNEED);
        touch(p, 42, 42);
        assert_eq!(munlock(p, PAGE), 0);
        assert_eq!(call(233, p, PAGE, MADV_DONTNEED), 0);
        touch(p, 0, 0);
        locked
    });
    run("mremap_preserves_and_grows_locked_vma", 0, || {
        let p = anon(1, RW);
        assert_eq!(mlock(p, PAGE), 0);
        assert_eq!(vmlck(), 4);
        let p = ok(remap(p, PAGE, 3 * PAGE));
        assert_eq!(vmlck(), 12);
        let _ = ok(remap(p, 3 * PAGE, PAGE));
        vmlck() as isize
    });
    run("mlockall_current_future_and_munlockall", 0, || {
        anon(1, PROT_NONE);
        assert_eq!(mlockall(MCL_CURRENT | MCL_FUTURE), 0);
        let current = vmlck();
        assert!(current > 0);
        anon(2, RW);
        assert_eq!(vmlck(), current + 8);
        let end = brk(0) + 2 * PAGE;
        assert_eq!(brk(end), end);
        assert_eq!(vmlck(), current + 16);
        assert_eq!(munlockall(), 0);
        assert_eq!(vmlck(), 0);
        anon(2, RW);
        vmlck() as isize
    });
    run(
        "mlockall_future_only_keeps_existing_and_clears_on_current_only",
        0,
        || {
            assert_eq!(mlock(anon(1, RW), PAGE), 0);
            assert_eq!(vmlck(), 4);
            assert_eq!(mlockall(MCL_FUTURE), 0);
            assert_eq!(vmlck(), 4);
            anon(1, RW);
            assert_eq!(vmlck(), 8);
            fork_ok(|| {
                // fork clears FUTURE, so set it again inside the process that execs.
                assert_eq!(mlock(anon(1, RW), PAGE), 0);
                assert_eq!(mlockall(MCL_FUTURE), 0);
                assert_eq!(vmlck(), 4);
                panic!(
                    "exec lock probe returned {}",
                    exec(c"/init", c"probe-exec-locks")
                );
            });
            assert_eq!(mlockall(MCL_CURRENT), 0);
            let current = vmlck();
            anon(1, RW);
            assert_eq!(vmlck(), current);
            0
        },
    );
    run("mlockall_onfault_future_charges_without_access", 0, || {
        assert_eq!(mlockall(MCL_FUTURE | MCL_ONFAULT), 0);
        anon(1, PROT_NONE);
        vmlck() as isize
    });
}

fn prlimit(resource: usize, soft: usize, hard: usize) -> isize {
    let limits = [soft, hard];
    call(261, 0, resource, limits.as_ptr() as usize)
}

fn limit(resource: usize, value: usize) {
    assert_eq!(prlimit(resource, value, value), 0);
}

fn set_uids(real: usize, effective: usize, saved: usize) {
    assert_eq!(call(147, real, effective, saved), 0);
    assert_eq!(call(174, 0, 0, 0), real as isize);
    assert_eq!(call(175, 0, 0, 0), effective as isize);
}

fn unprivileged() {
    set_uids(1000, 1000, 1000);
}

fn grow_stack() {
    // Move SP before the access so both kernels see a real stack growth fault.
    unsafe {
        asm!(
            "li t0, 262144",
            "sub sp, sp, t0",
            "sb zero, 0(sp)",
            "add sp, sp, t0",
            out("t0") _,
        );
    }
}

fn memory_limit_cases(run: &mut impl FnMut(&str, usize, fn() -> isize)) {
    run("rlimit_memlock_root_bypasses_zero", 0, || {
        limit(RLIMIT_MEMLOCK, 0);
        assert_eq!(call(175, 0, 0, 0), 0);
        mlock(anon(1, RW), PAGE)
    });
    run("rlimit_memlock_unpriv_zero_eperm_mapped", 0, || {
        limit(RLIMIT_MEMLOCK, 0);
        unprivileged();
        mlock(anon(1, RW), PAGE)
    });
    run(
        "rlimit_memlock_unpriv_zero_eperm_unmapped_and_len0",
        0,
        || {
            let p = anon(2, RW);
            assert_eq!(mlock(p, 2 * PAGE), 0);
            limit(RLIMIT_MEMLOCK, 0);
            unprivileged();
            assert_eq!(mlock(HOLE, PAGE), -1);
            assert_eq!(mlock(p, 0), -1);
            assert_eq!(mlockall(MCL_FUTURE), -1);
            assert_eq!(munlock(p, PAGE), 0);
            assert_eq!(vmlck(), 4);
            assert_eq!(munlockall(), 0);
            vmlck() as isize
        },
    );
    run(
        "rlimit_memlock_unpriv_quota_overlap_ok_exceed_enomem",
        0,
        || {
            limit(RLIMIT_MEMLOCK, 2 * PAGE);
            unprivileged();
            let p = anon(3, RW);
            assert_eq!(mlock(p, 2 * PAGE), 0);
            assert_eq!(mlock(p, 2 * PAGE), 0);
            let rc = mlock(p, 3 * PAGE);
            assert_eq!(vmlck(), 8);
            rc
        },
    );
    run(
        "rlimit_memlock_unpriv_mcl_future_mmap_and_mremap_eagain_brk_refused",
        0,
        || {
            limit(RLIMIT_MEMLOCK, PAGE);
            unprivileged();
            let in_place = ok(mmap(HOLE, PAGE, RW, PRIVATE | MAP_FIXED));
            let must_move = ok(mmap(HOLE + 4 * PAGE, PAGE, RW, PRIVATE | MAP_FIXED));
            ok(mmap(must_move + PAGE, PAGE, PROT_NONE, PRIVATE | MAP_FIXED));
            assert_eq!(mlockall(MCL_FUTURE), 0);
            let p = anon(1, RW);
            assert_eq!(vmlck(), 4);
            assert_eq!(mmap(0, PAGE, RW, PRIVATE), -11);
            assert_eq!(remap(p, PAGE, 2 * PAGE), -11);
            assert_eq!(remap(in_place, PAGE, 3 * PAGE), in_place as isize);
            assert_eq!(vmlck(), 4);
            let moved = ok(remap(must_move, PAGE, 3 * PAGE));
            assert_ne!(moved, must_move);
            assert_eq!(vmlck(), 4);
            let end = brk(0);
            assert_eq!(brk(end + PAGE), end);
            vmlck() as isize
        },
    );
    run(
        "rlimit_memlock_locked_mremap_growth_without_future",
        0,
        || {
            limit(RLIMIT_MEMLOCK, PAGE);
            unprivileged();
            let p = anon(1, RW);
            assert_eq!(mlock(p, PAGE), 0);
            let rc = remap(p, PAGE, 2 * PAGE);
            assert_eq!(vmlck(), 4);
            rc
        },
    );
    run(
        "prlimit_unpriv_cannot_raise_hard_eperm_soft_gt_hard_einval",
        0,
        || {
            limit(RLIMIT_DATA, MIB);
            unprivileged();
            assert_eq!(prlimit(RLIMIT_DATA, 2, 1), -22);
            assert_eq!(prlimit(RLIMIT_DATA, MIB / 4, MIB / 2), 0);
            prlimit(RLIMIT_DATA, MIB / 4, MIB)
        },
    );
    run("prlimit_reports_previous_soft_and_hard_limits", 0, || {
        limit(RLIMIT_DATA, MIB);
        let mut old = [0usize; 2];
        let new = [MIB / 4, MIB / 2];
        assert_eq!(
            sc(
                261,
                0,
                RLIMIT_DATA,
                new.as_ptr() as usize,
                old.as_mut_ptr() as usize,
                0,
                0
            ),
            0
        );
        assert_eq!(old, [MIB, MIB]);
        assert_eq!(
            sc(261, 0, RLIMIT_DATA, 0, old.as_mut_ptr() as usize, 0, 0),
            0
        );
        assert_eq!(old, new);
        0
    });
    run("rlimit_as_blocks_mmap_mremap_brk_even_for_root", 0, || {
        limit(RLIMIT_AS, 16 * MIB);
        assert_eq!(mmap(0, 32 * MIB, PROT_READ, PRIVATE), -12);
        let p = ok(mmap(0, 4 * MIB, PROT_READ, PRIVATE));
        assert_eq!(remap(p, 4 * MIB, 32 * MIB), -12);
        let end = brk(0);
        assert_eq!(brk(end + 32 * MIB), end);
        0
    });
    run(
        "rlimit_as_map_fixed_replaces_without_double_charge",
        0,
        || {
            // The replacement would exceed the cap if both old and new mappings were counted.
            limit(RLIMIT_AS, 6 * MIB);
            let p = ok(mmap(0, 4 * MIB, PROT_READ, PRIVATE));
            assert_eq!(mmap(p, 4 * MIB, RW, PRIVATE | MAP_FIXED), p as isize);
            touch(p, 0, 42);
            0
        },
    );
    run("rlimit_as_blocks_stack_growth_sigsegv", 0, || {
        fork_ok(grow_stack);
        let pid = clone_child(SIGCHLD);
        if pid == 0 {
            limit(RLIMIT_AS, 0);
            grow_stack();
            exit(0);
        }
        (wait(pid) & 0x7f) as isize
    });
    run("rlimit_data_blocks_brk_and_priv_rw_mmap", 0, || {
        limit(RLIMIT_DATA, 64 * 1024);
        let end = brk(0);
        assert_eq!(brk(end + 256 * 1024), end);
        mmap(0, 256 * 1024, RW, PRIVATE)
    });
    run(
        "rlimit_data_allows_priv_ro_and_shared_rw_blocks_mprotect_rw",
        0,
        || {
            limit(RLIMIT_DATA, 64 * 1024);
            let len = 256 * 1024;
            let p = ok(mmap(0, len, PROT_READ, PRIVATE));
            let rc = call(226, p, len, RW);
            let shared = ok(mmap(HOLE, len, RW, SHARED | MAP_FIXED));
            touch(shared, 0, 1);
            assert_eq!(remap(shared, len, len + 2 * PAGE), shared as isize);
            let smaller = ok(mmap(HOLE + 2 * len, PAGE, RW, SHARED | MAP_FIXED));
            ok(mmap(smaller + PAGE, PAGE, PROT_NONE, PRIVATE | MAP_FIXED));
            assert_ne!(ok(remap(smaller, PAGE, len)), smaller);

            let fd = file(c"/tmp_work/sh_grow", O_RDWR);
            assert_eq!(call(46, fd, 2 * PAGE, 0), 0); // ftruncate
            let file_map = ok(sc(222, HOLE + 3 * len, PAGE, RW, SHARED | MAP_FIXED, fd, 0));
            assert_eq!(remap(file_map, PAGE, 2 * PAGE), file_map as isize);
            touch(file_map + PAGE, 0, 42);
            assert_eq!(seek(fd, PAGE, 0), PAGE as isize);
            let mut byte = [0u8];
            assert_eq!(read_bytes(fd, &mut byte), 1);
            assert_eq!(byte, [42]);
            assert!(mmap(0, 2 * PAGE, RW, PRIVATE) >= 0);
            rc
        },
    );
}

static FSIZE_SIGNALS: AtomicUsize = AtomicUsize::new(0);
static CPU_PIPE: AtomicUsize = AtomicUsize::new(usize::MAX);
static CPU_SIGNALS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn handle_fsize(signal: usize) {
    if signal == SIGXFSZ {
        FSIZE_SIGNALS.fetch_add(1, Ordering::Relaxed);
    }
}

extern "C" fn handle_cpu(signal: usize) {
    if signal == SIGXCPU && CPU_SIGNALS.fetch_add(1, Ordering::Relaxed) == 0 {
        let fd = CPU_PIPE.load(Ordering::Relaxed);
        if fd != usize::MAX {
            let mut cur = [0usize; 2];
            assert_eq!(
                sc(261, 0, RLIMIT_CPU, 0, cur.as_mut_ptr() as usize, 0, 0),
                0
            );
            assert_eq!(cur, [1, 1]);
            assert_eq!(write_bytes(fd, b"x"), 1);
        }
    }
}

fn signal_handler(signal: usize, handler: extern "C" fn(usize)) {
    // RV64 kernel sigaction layout: handler, flags, one 64-bit signal mask.
    let action = [handler as usize, 0, 0];
    assert_eq!(sc(134, signal, action.as_ptr() as usize, 0, 8, 0, 0), 0);
}

fn signals(count: usize) {
    assert_eq!(FSIZE_SIGNALS.swap(0, Ordering::Relaxed), count);
}

fn write_bytes(fd: usize, bytes: &[u8]) -> isize {
    call(NR_WRITE, fd, bytes.as_ptr() as usize, bytes.len())
}

fn read_bytes(fd: usize, bytes: &mut [u8]) -> isize {
    call(NR_READ, fd, bytes.as_mut_ptr() as usize, bytes.len())
}

fn file(path: &CStr, flags: usize) -> usize {
    ok(openat(path, flags | O_CREAT | O_CLOEXEC, 0o644))
}

fn seek(fd: usize, offset: usize, whence: usize) -> isize {
    call(62, fd, offset, whence)
}

fn pipe() -> [u32; 2] {
    let mut ends = [0u32; 2];
    assert_eq!(call(59, ends.as_mut_ptr() as usize, 0, 0), 0);
    ends
}

fn assert_fsize_write(path: &CStr) -> isize {
    let fd = file(path, O_WRONLY);
    signal_handler(SIGXFSZ, handle_fsize);
    limit(RLIMIT_FSIZE, 10);
    assert_eq!(write_bytes(fd, b"0123456789abcdef"), 10);
    signals(0);
    assert_eq!(seek(fd, 0, 2), 10);
    let rc = write_bytes(fd, b"abcd");
    signals(1);
    assert_eq!(seek(fd, 100, 0), 100);
    assert_eq!(write_bytes(fd, b""), 0);
    signals(0);
    rc
}

fn assert_fsize_truncate(path: &CStr) -> isize {
    let fd = file(path, O_WRONLY);
    assert_eq!(write_bytes(fd, &[b'x'; 100]), 100);
    signal_handler(SIGXFSZ, handle_fsize);
    limit(RLIMIT_FSIZE, 10);
    assert_eq!(call(46, fd, 50, 0), 0);
    signals(0);
    assert_eq!(seek(fd, 0, 2), 50);
    let rc = call(46, fd, 60, 0);
    signals(1);
    assert_eq!(seek(fd, 0, 2), 50);
    assert_eq!(call(45, path.as_ptr() as usize, 61, 0), -27);
    signals(1);
    limit(RLIMIT_FSIZE, 0);
    let truncated = ok(openat(path, O_WRONLY | O_TRUNC, 0));
    assert_eq!(seek(truncated, 0, 2), 0);
    signals(0);
    rc
}

fn transfer_fsize(nr: usize, source: &CStr, target: &CStr) -> isize {
    let src = file(source, O_RDWR);
    let dst = file(target, O_WRONLY);
    assert_eq!(write_bytes(src, b"abcdefghijklmnop"), 16);
    assert_eq!(seek(src, 0, 0), 0);
    signal_handler(SIGXFSZ, handle_fsize);
    limit(RLIMIT_FSIZE, 10);
    let transfer = || match nr {
        71 => sc(nr, dst, src, 0, 16, 0, 0),  // sendfile
        285 => sc(nr, src, 0, dst, 0, 16, 0), // copy_file_range
        _ => unreachable!(),
    };
    assert_eq!(transfer(), 10);
    signals(usize::from(nr == 71));
    assert_eq!(seek(dst, 0, 2), 10);
    let rc = transfer();
    signals(1);
    rc
}

fn file_limit_cases(run: &mut impl FnMut(&str, usize, fn() -> isize)) {
    run(
        "rlimit_fsize_write_partial_then_efbig_and_sigxfsz",
        0,
        || assert_fsize_write(c"/tmp_work/write"),
    );
    run(
        "rlimit_fsize_pwrite_writev_append_and_copy_file_range",
        0,
        || {
            const O_APPEND: usize = 0o2000;
            let path = c"/tmp_work/append";
            let fd = file(path, O_WRONLY | O_APPEND);
            assert_eq!(write_bytes(fd, b"0123456789"), 10);
            assert_eq!(seek(fd, 0, 0), 0);
            let src = file(c"/tmp_work/copy_src", O_RDWR);
            let dst = file(c"/tmp_work/copy_dst", O_WRONLY);
            assert_eq!(write_bytes(src, b"abcdefghijklmnop"), 16);
            assert_eq!(seek(src, 0, 0), 0);
            signal_handler(SIGXFSZ, handle_fsize);
            limit(RLIMIT_FSIZE, 10);
            let bytes = b"abcd";
            assert_eq!(
                sc(68, dst, bytes.as_ptr() as usize, bytes.len(), 10, 0, 0),
                -27
            );
            signals(1);
            let iov = [bytes.as_ptr() as usize, bytes.len()];
            assert_eq!(call(66, fd, iov.as_ptr() as usize, 1), -27);
            signals(1);
            assert_eq!(write_bytes(fd, bytes), -27);
            signals(1);
            let append = |bytes: &[u8]| sc(68, fd, bytes.as_ptr() as usize, bytes.len(), 0, 0, 0);
            assert_eq!(append(b"XY"), -27);
            signals(1);
            assert_eq!(sc(70, fd, iov.as_ptr() as usize, 1, 0, 0, 0), -27); // pwritev
            signals(1);
            assert_eq!(seek(fd, 0, 1), 0);
            limit(RLIMIT_FSIZE, 12);
            assert_eq!(append(b"XY"), 2);
            signals(0);
            assert_eq!(seek(fd, 0, 1), 0);
            assert_eq!(seek(fd, 0, 2), 12);
            assert_eq!(seek(fd, 0, 0), 0);
            limit(RLIMIT_FSIZE, 10);
            assert_eq!(sc(285, src, 0, dst, 0, 16, 0), 10);
            signals(0);
            let rc = sc(285, src, 0, dst, 0, 16, 0);
            signals(1);
            rc
        },
    );
    run(
        "rlimit_fsize_truncate_grow_efbig_shrink_above_limit_ok",
        0,
        || assert_fsize_truncate(c"/tmp_work/trunc"),
    );
    run("rlimit_fsize_pipe_and_chardev_exempt", 0, || {
        signal_handler(SIGXFSZ, handle_fsize);
        limit(RLIMIT_FSIZE, 0);
        let [rx, tx] = pipe();
        assert_eq!(write_bytes(tx as usize, b"x"), 1);
        let mut byte = [0u8; 1];
        assert_eq!(read_bytes(rx as usize, &mut byte), 1);
        assert_eq!(&byte, b"x");
        let fd = ok(openat(c"/dev/null", O_WRONLY, 0));
        let rc = write_bytes(fd, b"abc");
        signals(0);
        rc
    });
    run("rlimit_fsize_ext4_write_and_truncate", 0, || {
        fork_ok(|| assert_eq!(assert_fsize_write(c"/ext4_work/write"), -27));
        assert_fsize_truncate(c"/ext4_work/trunc")
    });
    run("rlimit_fsize_tmpfs_sendfile", 0, || {
        transfer_fsize(71, c"/tmp_work/send_src", c"/tmp_work/send_dst")
    });
    run("rlimit_fsize_ext4_sendfile", 0, || {
        transfer_fsize(71, c"/ext4_work/send_src", c"/ext4_work/send_dst")
    });
    run("rlimit_fsize_ext4_copy_file_range", 0, || {
        transfer_fsize(285, c"/ext4_work/copy_src", c"/ext4_work/copy_dst")
    });
    run(
        "rlimit_fsize_sendfile_eof_at_limit_does_not_signal",
        0,
        || {
            let src = file(c"/tmp_work/send_eof_src", O_RDWR);
            let dst = file(c"/tmp_work/send_eof_dst", O_WRONLY);
            assert_eq!(write_bytes(src, b"0123456789"), 10);
            assert_eq!(seek(src, 0, 0), 0);
            signal_handler(SIGXFSZ, handle_fsize);
            limit(RLIMIT_FSIZE, 10);
            assert_eq!(sc(71, dst, src, 0, 16, 0, 0), 10);
            signals(0);
            0
        },
    );
    run("rlimit_fsize_sendfile_signals_after_full_chunks", 0, || {
        let src = file(c"/tmp_work/send_chunk_src", O_RDWR);
        let dst = file(c"/tmp_work/send_chunk_dst", O_WRONLY);
        let data = [1; PAGE];
        for _ in 0..3 {
            assert_eq!(write_bytes(src, &data), PAGE as isize);
        }
        assert_eq!(seek(src, 0, 0), 0);
        signal_handler(SIGXFSZ, handle_fsize);
        limit(RLIMIT_FSIZE, 2 * PAGE);
        assert_eq!(sc(71, dst, src, 0, 3 * PAGE, 0, 0), (2 * PAGE) as isize);
        signals(1);
        0
    });
    run("rlimit_fsize_writev_partial_and_signal_at_limit", 0, || {
        let fd = file(c"/tmp_work/writev", O_WRONLY);
        let first = b"abcdefgh";
        let second = b"ijklmnop";
        let iov = [
            first.as_ptr() as usize,
            first.len(),
            second.as_ptr() as usize,
            second.len(),
        ];
        signal_handler(SIGXFSZ, handle_fsize);
        limit(RLIMIT_FSIZE, 10);
        assert_eq!(call(66, fd, iov.as_ptr() as usize, 2), 10);
        signals(0);
        let rc = call(66, fd, iov.as_ptr() as usize, 2);
        signals(1);
        rc
    });
}

const SCHED_OTHER: usize = 0;
const SCHED_FIFO: usize = 1;
const SCHED_RR: usize = 2;

fn sched_setscheduler(pid: usize, policy: usize, priority: i32) -> isize {
    call(119, pid, policy, (&raw const priority) as usize)
}

fn sched_setparam(priority: i32) -> isize {
    call(118, 0, (&raw const priority) as usize, 0)
}

fn sched_setattr(policy: usize, priority: u32) -> isize {
    // Linux sched_attr v0 (48 bytes), with sched_flags and syscall flags zero.
    let mut attr = [0u64; 6];
    attr[0] = (policy as u64) << 32 | 48;
    attr[2] = u64::from(priority) << 32;
    call(274, 0, attr.as_ptr() as usize, 0)
}

fn check_self_rt_downgrade() {
    limit(RLIMIT_RTPRIO, 20);
    unprivileged();
    assert_eq!(sched_setscheduler(0, SCHED_FIFO, 20), 0);
    limit(RLIMIT_RTPRIO, 5);
    assert_eq!(sched_setscheduler(0, SCHED_FIFO, 20), 0);
    assert_eq!(sched_setscheduler(0, SCHED_FIFO, 15), 0);
    assert_eq!(sched_setparam(12), 0);
    assert_eq!(sched_setscheduler(0, SCHED_FIFO, 13), -1);
    assert_eq!(sched_setscheduler(0, SCHED_RR, 12), 0);
    assert_eq!(sched_setscheduler(0, SCHED_RR, 13), -1);
    assert_eq!(sched_setattr(SCHED_FIFO, 10), 0);
    limit(RLIMIT_RTPRIO, 0);
    assert_eq!(sched_setscheduler(0, SCHED_FIFO, 10), 0);
    assert_eq!(sched_setscheduler(0, SCHED_FIFO, 8), 0);
    assert_eq!(sched_setparam(7), 0);
    assert_eq!(sched_setscheduler(0, SCHED_FIFO, 8), -1);
    assert_eq!(sched_setscheduler(0, SCHED_RR, 7), -1);
    assert_eq!(sched_setattr(SCHED_RR, 7), -1);
    assert_eq!(sched_setscheduler(0, SCHED_OTHER, 0), 0);
    assert_eq!(sched_setscheduler(0, SCHED_FIFO, 1), -1);
}

fn wait_for_rtprio_stage(stage: &AtomicUsize) {
    for _ in 0..100_000 {
        if stage.load(Ordering::Acquire) != 0 {
            return;
        }
        assert_eq!(call(124, 0, 0, 0), 0); // sched_yield
    }
    panic!("timed out waiting for the target's RLIMIT_RTPRIO update");
}

fn check_cross_process_rtprio(
    target_limit: i32,
    caller_limit: usize,
    denied_priority: i32,
    lower_limit: bool,
    ready: &AtomicUsize,
    lowered: &AtomicUsize,
) {
    let [rx, tx] = pipe().map(|fd| fd as usize);
    let target = clone_child(SIGCHLD);
    if target == 0 {
        assert_eq!(close(tx), 0);
        limit(RLIMIT_RTPRIO, target_limit as usize);
        unprivileged();
        ready.store(1, Ordering::Release);

        // The FIFO target must block so the ordinary caller can run on one CPU.
        let mut command = [0];
        let n = read_bytes(rx, &mut command);
        if lower_limit && n == 1 {
            limit(RLIMIT_RTPRIO, 0);
            lowered.store(1, Ordering::Release);
            assert_eq!(read_bytes(rx, &mut command), 0);
        } else {
            assert_eq!(n, 0);
        }
        exit(0);
    }
    assert!(target > 0);
    let caller = clone_child(SIGCHLD);
    if caller == 0 {
        assert_eq!(close(rx), 0);
        limit(RLIMIT_RTPRIO, caller_limit);
        unprivileged();
        wait_for_rtprio_stage(ready);

        let target = target as usize;
        assert_eq!(sched_setscheduler(target, SCHED_FIFO, denied_priority), -1);
        assert_eq!(sched_setscheduler(target, SCHED_FIFO, target_limit), 0);
        if lower_limit {
            assert_eq!(write_bytes(tx, b"x"), 1);
            wait_for_rtprio_stage(lowered);
            assert_eq!(sched_setscheduler(target, SCHED_FIFO, 8), 0);
            assert_eq!(sched_setscheduler(target, SCHED_RR, 8), -1);
            assert_eq!(sched_setscheduler(target, SCHED_FIFO, 9), -1);
        }
        exit(0);
    }
    assert_eq!(close(rx), 0);
    assert_eq!(close(tx), 0);
    let caller_status = wait(caller);
    let target_status = wait(target);
    assert_eq!(caller_status, 0);
    assert_eq!(target_status, 0);
}

fn process_limit_cases(run: &mut impl FnMut(&str, usize, fn() -> isize)) {
    run("rlimit_nproc_root_and_euid0_and_ruid0_exempt", 0, || {
        limit(RLIMIT_NPROC, 0);
        set_uids(0, 0, 0);
        fork_ok(|| {});
        set_uids(0, 1000, 0);
        fork_ok(|| {});
        set_uids(0, 0, 0);
        set_uids(1000, 0, 0);
        fork_ok(|| {});
        0
    });
    run("rlimit_nproc_unpriv_process_zombie_and_reap", 0, || {
        unprivileged();
        limit(RLIMIT_NPROC, 2);
        let pid = clone_child(SIGCHLD);
        if pid == 0 {
            exit(0);
        }
        assert!(pid > 0);
        // P_PID, WEXITED | WNOWAIT: observe exit without releasing the slot.
        let mut info = [0u64; 16];
        assert_eq!(
            sc(
                95,
                1,
                pid as usize,
                info.as_mut_ptr() as usize,
                4 | 0x0100_0000,
                0,
                0
            ),
            0
        );
        assert_eq!(info[2] as u32, pid as u32);
        let rc = clone_child(SIGCHLD);
        if rc == 0 {
            exit(255);
        }
        assert_eq!(wait(pid), 0);
        fork_ok(|| {});
        rc
    });
    run("rlimit_nproc_unpriv_clone_thread_enforced", 0, || {
        unprivileged();
        limit(RLIMIT_NPROC, 1);
        // CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD.
        // Use an assembly child branch because clone changes SP on success.
        let stack = anon(1, RW) + PAGE;
        let rc: isize;
        unsafe {
            asm!(
                "ecall",
                "bnez a0, 2f",
                "li a7, 93",
                "ecall",
                "2:",
                inlateout("a0") 0x10f00usize => rc,
                in("a1") stack, in("a2") 0usize, in("a3") 0usize,
                in("a4") 0usize, in("a7") NR_CLONE,
                options(nostack)
            );
        }
        rc
    });
    run("rlimit_cpu_soft_sigxcpu_and_hard_sigkill", 0, || {
        fork_ok(|| {
            let [rx2, _tx2] = pipe();
            signal_handler(SIGXCPU, handle_cpu);
            // The limit update may deliver the first signal before read enters
            // the kernel. A sibling keeps charging CPU time while read sleeps.
            // Block SIGXCPU in the sibling so only the reader can handle it.
            let mask = 1u64 << (SIGXCPU - 1);
            let sigmask = |how| sc(135, how, (&raw const mask) as usize, 0, 8, 0, 0);
            assert_eq!(sigmask(0), 0);
            let stack = anon(1, RW) + PAGE;
            let tid: isize;
            // SAFETY: The child uses its own stack and never returns to Rust.
            unsafe {
                asm!(
                    "ecall",
                    "bnez a0, 3f",
                    "2: j 2b",
                    "3:",
                    inlateout("a0") 0x10f00usize => tid,
                    in("a1") stack, in("a2") 0usize, in("a3") 0usize,
                    in("a4") 0usize, in("a7") NR_CLONE,
                    options(nostack),
                );
            }
            assert!(tid > 0);
            assert_eq!(sigmask(1), 0);
            assert_eq!(prlimit(RLIMIT_CPU, 0, 2), 0);
            assert_eq!(read_bytes(rx2 as usize, &mut [0u8]), -4);
            assert!(CPU_SIGNALS.load(Ordering::Relaxed) >= 1);
        });
        let [rx, tx] = pipe();
        let pid = clone_child(SIGCHLD);
        if pid == 0 {
            assert_eq!(close(rx as usize), 0);
            CPU_PIPE.store(tx as usize, Ordering::Relaxed);
            signal_handler(SIGXCPU, handle_cpu);
            assert_eq!(prlimit(RLIMIT_CPU, 0, 1), 0);
            loop {
                core::hint::spin_loop();
            }
        }
        assert_eq!(close(tx as usize), 0);
        let result = (wait(pid) & 0x7f) as isize;
        let mut buf = [0u8; 2];
        assert_eq!(read_bytes(rx as usize, &mut buf), 1);
        assert_eq!(buf[0], b'x');
        assert_eq!(read_bytes(rx as usize, &mut buf), 0);
        result
    });
    run("rlimit_inherited_across_fork", 0, || {
        limit(RLIMIT_DATA, 64 * 1024);
        fork_ok(|| {
            assert_eq!(mmap(0, 256 * 1024, RW, PRIVATE), -12);
        });
        0
    });
    run("rlimit_rtprio_target_limit_and_rt_downgrade", 0, || {
        fork_ok(check_self_rt_downgrade);

        let addr = ok(mmap(0, PAGE, RW, SHARED));
        // SAFETY: The page is aligned and zero-filled. Both children inherit
        // the shared mapping and access these words only through atomics.
        let [first_ready, first_lowered, second_ready, second_lowered] =
            unsafe { &*(addr as *const [AtomicUsize; 4]) };
        check_cross_process_rtprio(5, 20, 10, false, first_ready, first_lowered);
        check_cross_process_rtprio(10, 0, 11, true, second_ready, second_lowered);
        0
    });
}

const PACKAGE: &CStr = c"/ext4_work/alpha_pkg_95";
const SLOT: &CStr = c"/custom_fhs_slot";
const LOADER: &CStr = c"/custom_fhs_slot/rtld_dir/ld_alpha_95.so";
const WORKER: &CStr = c"/custom_fhs_slot/app_dir/worker_zeta_95";

fn install_interpreter() {
    let src = ok(openat(c"/init", O_RDONLY, 0));
    let dst = file(LOADER, O_WRONLY | O_TRUNC);
    let mut buf = [0u8; PAGE];
    loop {
        let size = ok(read_bytes(src, &mut buf));
        if size == 0 {
            break;
        }
        assert_eq!(write_bytes(dst, &buf[..size]), size as isize);
    }
    assert_eq!(close(dst), 0);
    assert_eq!(close(src), 0);
    assert_eq!(chmod(LOADER, 0o755), 0);
}

fn custom_interp() -> isize {
    for path in [
        PACKAGE,
        c"/ext4_work/alpha_pkg_95/rtld_dir",
        c"/ext4_work/alpha_pkg_95/app_dir",
    ] {
        assert_eq!(mkdir(path, 0o755), 0);
    }
    assert_eq!(mount(Some(PACKAGE), SLOT, None, 4096), 0); // MS_BIND
    install_interpreter();
    write_pt_interp_elf(WORKER, LOADER.to_bytes_with_nul(), 1000, 0, 0o4755);

    limit(RLIMIT_RTPRIO, 2);
    set_uids(0, 1000, 0);
    let priority = 2i32;
    assert_eq!(call(119, 0, 1, (&raw const priority) as usize), 0); // SCHED_FIFO
    set_uids(0, 0, 0);
    panic!(
        "exec custom worker returned {}",
        exec(WORKER, c"probe-custom-interp")
    );
}

fn interpreter_entry(sp: *const usize) -> ! {
    assert_ne!(auxv(sp, 7), 0); // AT_BASE
    assert_eq!(auxv(sp, 9), 0x4000_00c0); // AT_ENTRY of the main ELF
    assert_eq!(auxv(sp, 11), 0);
    assert_eq!(auxv(sp, 12), 1000);
    assert_eq!(auxv(sp, 23), 1); // AT_SECURE
    assert_eq!(call(174, 0, 0, 0), 0);
    assert_eq!(call(175, 0, 0, 0), 1000);
    assert_eq!(call(120, 0, 0, 0), 1); // sched_getscheduler
    let mut priority = 0i32;
    assert_eq!(call(121, 0, (&raw mut priority) as usize, 0), 0);
    assert_eq!(priority, 2);
    assert_eq!(vmlck(), 0);
    assert_eq!(mlock(anon(1, RW), PAGE), 0);
    assert_eq!(vmlck(), 4);
    assert_eq!(assert_fsize_write(c"/tmp_work/interp_write"), -27);
    exit(64); // isolated() reports a successful composite case as zero.
}

fn prepare_environment() {
    for (probe, fs, target) in [
        (c"/proc/mounts", c"proc", c"/proc"),
        (c"/dev/null", c"devtmpfs", c"/dev"),
    ] {
        match open_result(probe, O_RDONLY, 0) {
            -2 => assert_eq!(mount(Some(fs), target, Some(fs), 0), 0),
            rc => assert_eq!(rc, 0),
        }
    }
    ok(call(166, 0, 0, 0)); // umask
    assert_eq!(mount(Some(c"tmpfs"), c"/tmp_work", Some(c"tmpfs"), 0), 0);
    assert_eq!(chmod(c"/tmp_work", 0o1777), 0);
    mount_ext4();
}

#[unsafe(no_mangle)]
extern "C" fn main_entry(sp: *const usize) -> ! {
    // SAFETY: Linux entry stack holds argc and then argc NUL-terminated argv entries.
    unsafe {
        if *sp == 2 {
            let arg = CStr::from_ptr(*sp.add(2) as *const c_char);
            match arg.to_bytes() {
                b"probe-exec-locks" => {
                    assert_eq!(vmlck(), 0);
                    anon(1, RW);
                    assert_eq!(vmlck(), 0);
                    exit(0);
                }
                b"probe-custom-interp" => interpreter_entry(sp),
                _ => {}
            }
        }
    }
    prepare_environment();
    let mut passed = true;
    let mut run = |name: &str, flags, check| passed &= isolated(name, flags, check);
    vma_cases(&mut run);
    memory_limit_cases(&mut run);
    file_limit_cases(&mut run);
    process_limit_cases(&mut run);
    run(
        "anti_spec_custom_dir_bind_pt_interp_creds_sched_mlock_rlimit",
        CLONE_NEWNS,
        custom_interp,
    );
    run(
        "anti_spec_private_bind_not_visible_to_next_child",
        0,
        || open_result(WORKER, O_RDONLY, 0),
    );
    run("fhs_standard_root_files_and_writable_var", 0, || {
        for dir in [
            c"/bin",
            c"/dev",
            c"/etc",
            c"/lib",
            c"/proc",
            c"/sbin",
            c"/tmp",
            c"/usr/bin",
            c"/var/tmp",
        ] {
            assert_eq!(open_result(dir, 0o200000, 0), 0); // O_DIRECTORY
        }
        let mut bytes = [0; 128];
        assert_eq!(
            read_file(c"/etc/passwd", &mut bytes),
            Ok(b"root:x:0:0:root:/root:/bin/sh\n".as_slice())
        );
        assert_eq!(
            read_file(c"/etc/group", &mut bytes),
            Ok(b"root:x:0:\n".as_slice())
        );
        write_file(c"/var/stage2-proof", b"FHS root write persisted\n", 0o644);
        0
    });
    assert!(passed, "one or more isolated cases did not complete");
    assert_eq!(call(81, 0, 0, 0), 0); // sync
    assert_eq!(call(39, c"/ext4_work".as_ptr() as usize, 0, 0), 0);
    writeln!(Serial, "MLOCK_RLIMIT_DIFF_DONE").unwrap();
    exit(0);
}
